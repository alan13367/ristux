//! What the shell knows while it runs.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::CString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    rc::Rc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    arithmetic,
    jobs::{Jobs, Traps},
    parse::{Aliases, Parser, is_name, name_len},
    syntax::{Command, Kind},
    variables::{Value, Variable, Variables},
};

/// Why commands do not go on in the usual way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flow {
    Exit(i32),
    Return(i32),
    Break(usize),
    Continue(usize),
    /// Something was wrong: goes on with the next line of the input.
    Discard(i32),
}

pub type Run<T = i32> = Result<T, Flow>;

macro_rules! switches {
    ($(#[$doc:meta])* $kind:ident, $table:ident: $($variant:ident $name:literal $letter:literal,)*) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[allow(dead_code, reason = "some are only known, so that scripts can set them")]
        pub enum $kind {
            $($variant,)*
        }

        pub const $table: &[($kind, &str, u8)] = &[$(($kind::$variant, $name, $letter),)*];
    };
}

switches! {
    /// What `set` turns on and off, with its letter if it has one.
    Setting, SETTINGS:
    AllExport "allexport" b'a',
    BraceExpand "braceexpand" b'B',
    Emacs "emacs" b' ',
    ErrExit "errexit" b'e',
    ErrTrace "errtrace" b'E',
    FuncTrace "functrace" b'T',
    HashAll "hashall" b'h',
    HistExpand "histexpand" b'H',
    History "history" b' ',
    IgnoreEof "ignoreeof" b' ',
    InteractiveComments "interactive-comments" b' ',
    Keyword "keyword" b'k',
    Monitor "monitor" b'm',
    NoClobber "noclobber" b'C',
    NoExec "noexec" b'n',
    NoGlob "noglob" b'f',
    NoLog "nolog" b' ',
    Notify "notify" b'b',
    NoUnset "nounset" b'u',
    OneCmd "onecmd" b't',
    Physical "physical" b'P',
    PipeFail "pipefail" b' ',
    Posix "posix" b' ',
    Privileged "privileged" b'p',
    Verbose "verbose" b'v',
    Vi "vi" b' ',
    XTrace "xtrace" b'x',
}

switches! {
    /// What `shopt` turns on and off.
    Extra, EXTRAS:
    AutoCd "autocd" b' ',
    AssocExpandOnce "assoc_expand_once" b' ',
    CdableVars "cdable_vars" b' ',
    CdSpell "cdspell" b' ',
    CheckHash "checkhash" b' ',
    CheckJobs "checkjobs" b' ',
    CheckWinsize "checkwinsize" b' ',
    CmdHist "cmdhist" b' ',
    CompleteFullquote "complete_fullquote" b' ',
    DirExpand "direxpand" b' ',
    DirSpell "dirspell" b' ',
    DotGlob "dotglob" b' ',
    ExecFail "execfail" b' ',
    ExpandAliases "expand_aliases" b' ',
    ExtDebug "extdebug" b' ',
    ExtGlob "extglob" b' ',
    ExtQuote "extquote" b' ',
    FailGlob "failglob" b' ',
    ForceFignore "force_fignore" b' ',
    GlobAsciiRanges "globasciiranges" b' ',
    GlobSkipDots "globskipdots" b' ',
    GlobStar "globstar" b' ',
    GnuErrFmt "gnu_errfmt" b' ',
    HistAppend "histappend" b' ',
    HistReedit "histreedit" b' ',
    HistVerify "histverify" b' ',
    HostComplete "hostcomplete" b' ',
    HupOnExit "huponexit" b' ',
    InheritErrexit "inherit_errexit" b' ',
    InteractiveComments "interactive_comments" b' ',
    LastPipe "lastpipe" b' ',
    LitHist "lithist" b' ',
    LocalVarInherit "localvar_inherit" b' ',
    LocalVarUnset "localvar_unset" b' ',
    LoginShell "login_shell" b' ',
    MailWarn "mailwarn" b' ',
    NoCaseGlob "nocaseglob" b' ',
    NoCaseMatch "nocasematch" b' ',
    NoExpandTranslation "noexpand_translation" b' ',
    NullGlob "nullglob" b' ',
    PatsubReplacement "patsub_replacement" b' ',
    ProgComp "progcomp" b' ',
    ProgCompAlias "progcomp_alias" b' ',
    PromptVars "promptvars" b' ',
    RestrictedShell "restricted_shell" b' ',
    ShiftVerbose "shift_verbose" b' ',
    SourcePath "sourcepath" b' ',
    VarRedirClose "varredir_close" b' ',
    XpgEcho "xpg_echo" b' ',
}

/// A function that runs, or a file that is read by `.`.
pub struct Call {
    pub name: Rc<str>,
    /// The line of the caller.
    pub line: u32,
    pub source: Rc<str>,
    pub is_function: bool,
}

/// Which element of an array.
#[derive(Clone, Debug)]
pub enum Key {
    Number(i64),
    Text(Vec<u8>),
}

pub struct Shell {
    pub variables: Variables,
    pub functions: HashMap<Rc<str>, (Rc<Command>, Rc<str>)>,
    /// The names of those that other shells get, too.
    pub exported_functions: BTreeSet<Rc<str>>,
    pub aliases: Rc<Aliases>,
    settings: u64,
    extras: u64,
    pub name: Vec<u8>,
    pub arguments: Vec<Vec<u8>>,
    pub status: i32,
    pub pipe_status: Vec<i32>,
    /// The status of the last command in `$(...)`, for commands that consist only of it.
    pub substituted: Option<i32>,
    pub line: u32,
    pub calls: Vec<Call>,
    /// The file that is read now.
    pub source: Rc<str>,
    pub loops: usize,
    /// How many conditions surround the commands, where failures are expected.
    pub conditions: usize,
    pub jobs: Jobs,
    pub traps: Traps,
    pub is_interactive: bool,
    pub is_login: bool,
    /// Whether the user knows that stopped jobs would be left behind.
    pub warned_about_jobs: bool,
    /// Whether the commands come from `-c`.
    pub is_command: bool,
    pub subshells: usize,
    pub process: i32,
    /// Where commands were found.
    pub found: BTreeMap<Vec<u8>, (Vec<u8>, usize)>,
    /// The path that `found` belongs to.
    pub searched: Vec<u8>,
    pub directory: Vec<u8>,
    pub directories: Vec<Vec<u8>>,
    pub history: Vec<Vec<u8>>,
    /// How many of these lines are in the file.
    pub saved_history: usize,
    /// What was deleted last while typing.
    pub cut: Vec<u8>,
    /// Files and processes of `<(...)`, which last as long as the command.
    pub substitutions: Vec<i32>,
    /// The place inside an argument with several options, for `getopts`.
    pub option_place: (i64, usize),
    random: u32,
    started: Instant,
    seconds: i64,
    pub command: Rc<[u8]>,
    /// The lowest address that the stack may reach.
    stack_end: usize,
}

pub fn c_string(text: &[u8]) -> CString {
    // Nothing behind a zero byte can be given to the system.
    let end = text
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(text.len());
    CString::new(&text[..end]).unwrap_or_default()
}

/// Writes everything, and gives whether that worked.
pub fn write_to(fd: i32, mut text: &[u8]) -> bool {
    while !text.is_empty() {
        // SAFETY: The address and the length belong to the text.
        let written = unsafe { libc::write(fd, text.as_ptr().cast(), text.len()) };
        if written < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        text = &text[written as usize..];
    }
    true
}

/// The message of the last error of the system.
pub fn last_error() -> String {
    ristux_programs::describe(&std::io::Error::last_os_error())
}

pub fn show(text: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(text)
}

/// Where the stack should not go on, some way before its real end.
fn stack_end() -> usize {
    const USUAL: u64 = 8 << 20;
    let mut limit = libc::rlimit {
        rlim_cur: USUAL as libc::rlim_t,
        rlim_max: 0,
    };
    // SAFETY: The structure is valid for the result.
    unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut limit) };
    // Others can have asked for more, but nobody knows whether that much is free.
    let size = (limit.rlim_cur as u64).min(USUAL << 3) as usize;
    (&raw const limit as usize).saturating_sub(size / 4 * 3)
}

/// The variables that change by themselves.
const DYNAMIC: &[&str] = &[
    "BASHOPTS",
    "BASHPID",
    "BASH_COMMAND",
    "BASH_LINENO",
    "BASH_SOURCE",
    "BASH_SUBSHELL",
    "DIRSTACK",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "FUNCNAME",
    "GROUPS",
    "LINENO",
    "PIPESTATUS",
    "RANDOM",
    "SECONDS",
    "SHELLOPTS",
    "SRANDOM",
];

impl Shell {
    /// Whether the stack has room for more commands inside commands.
    pub fn has_room(&self) -> bool {
        let here = 0_u8;
        &raw const here as usize > self.stack_end
    }

    pub fn new(name: Vec<u8>) -> Self {
        // SAFETY: These calls have no conditions.
        let (process, parent, user, real_user) = unsafe {
            (
                libc::getpid(),
                libc::getppid(),
                libc::geteuid(),
                libc::getuid(),
            )
        };
        let mut shell = Self {
            variables: Variables::default(),
            functions: HashMap::new(),
            exported_functions: BTreeSet::new(),
            aliases: Rc::default(),
            settings: 0,
            extras: 0,
            name,
            arguments: Vec::new(),
            status: 0,
            pipe_status: vec![0],
            substituted: None,
            line: 1,
            calls: Vec::new(),
            source: "main".into(),
            loops: 0,
            conditions: 0,
            jobs: Jobs::default(),
            traps: Traps::default(),
            is_interactive: false,
            is_login: false,
            warned_about_jobs: false,
            is_command: false,
            subshells: 0,
            process,
            found: BTreeMap::new(),
            searched: Vec::new(),
            directory: Vec::new(),
            directories: Vec::new(),
            history: Vec::new(),
            saved_history: 0,
            cut: Vec::new(),
            substitutions: Vec::new(),
            option_place: (1, 0),
            random: process as u32,
            started: Instant::now(),
            seconds: 0,
            command: Rc::from(&b""[..]),
            stack_end: stack_end(),
        };
        for setting in [
            Setting::BraceExpand,
            Setting::HashAll,
            Setting::InteractiveComments,
        ] {
            shell.set(setting, true);
        }
        for extra in [
            Extra::CheckWinsize,
            Extra::CmdHist,
            Extra::CompleteFullquote,
            Extra::ExtQuote,
            Extra::ForceFignore,
            Extra::GlobAsciiRanges,
            Extra::GlobSkipDots,
            Extra::HostComplete,
            Extra::InteractiveComments,
            Extra::PatsubReplacement,
            Extra::ProgComp,
            Extra::PromptVars,
            Extra::SourcePath,
        ] {
            shell.set_extra(extra, true);
        }
        shell.read_environment();
        shell.set_default(
            "PATH",
            b"/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
        shell.set_default("TERM", b"dumb");
        let program = shell.own_file();
        let mut host = [0_u8; 256];
        // SAFETY: The buffer is valid, and its last byte stays zero.
        unsafe { libc::gethostname(host.as_mut_ptr().cast(), host.len() - 1) };
        let host_len = host.iter().position(|byte| *byte == 0).unwrap_or(0);
        let machine = std::env::consts::ARCH;
        let system = if cfg!(target_os = "linux") {
            "linux-gnu"
        } else {
            "ristux"
        };
        for (name, value) in [
            ("BASH", program.as_slice()),
            ("BASH_VERSION", b"5.2.0(1)-release"),
            ("HOSTNAME", &host[..host_len]),
            ("HOSTTYPE", machine.as_bytes()),
            ("MACHTYPE", format!("{machine}-pc-{system}").as_bytes()),
            ("OSTYPE", system.as_bytes()),
            ("IFS", b" \t\n"),
            ("OPTIND", b"1"),
            ("OPTERR", b"1"),
            ("PS4", b"+ "),
            ("UID", real_user.to_string().as_bytes()),
            ("EUID", user.to_string().as_bytes()),
            ("PPID", parent.to_string().as_bytes()),
        ] {
            let variable = shell.variables.exact_mut(name);
            variable.value = Value::Text(value.to_vec());
            variable.is_exported = false;
            variable.is_readonly = matches!(name, "UID" | "EUID" | "PPID");
            variable.is_integer = variable.is_readonly;
        }
        let version = ["5", "2", "0", "1", "release", machine];
        let version = version.iter().map(|part| part.as_bytes().to_vec());
        let versions = shell.variables.exact_mut("BASH_VERSINFO");
        versions.value = Value::List((0..).zip(version).collect());
        versions.is_readonly = true;
        let level = shell
            .variables
            .text("SHLVL")
            .and_then(|level| show(level).parse::<i64>().ok());
        let level = level.unwrap_or(0).saturating_add(1);
        shell.export("SHLVL", level.to_string().as_bytes());
        shell.find_directory();
        shell
    }

    /// The file of this shell, under the name that it was called by.
    fn own_file(&self) -> Vec<u8> {
        let name = self.name.strip_prefix(b"-").unwrap_or(&self.name);
        if name.starts_with(b"/") {
            return name.to_vec();
        }
        let is_plain = !name.contains(&b'/');
        let found = self
            .files_named(name)
            .into_iter()
            .next()
            .filter(|_| is_plain);
        let program = || std::env::current_exe().map(|path| path.into_os_string().into_vec());
        found
            .or_else(|| program().ok())
            .unwrap_or_else(|| b"/bin/bash".to_vec())
    }

    fn read_environment(&mut self) {
        for (name, value) in std::env::vars_os() {
            let (name, value) = (name.into_vec(), value.into_vec());
            if is_name(&name) {
                self.export(&show(&name), &value);
            } else if let Some(name) = name
                .strip_prefix(b"BASH_FUNC_")
                .and_then(|name| name.strip_suffix(b"%%"))
            {
                self.import_function(name, &value);
            }
        }
    }

    /// Takes over a function that another shell has exported.
    fn import_function(&mut self, name: &[u8], value: &[u8]) {
        let mut parser = Parser::new([name, b" ", value].concat(), 1);
        // Anything but a single function could do things that nobody has asked for.
        let Ok(Some(list)) = parser.next() else {
            return;
        };
        if !parser.is_at_end()
            || list.len() != 1
            || !list[0].rest.is_empty()
            || list[0].in_background
        {
            return;
        }
        if let [
            Command {
                kind: Kind::Function(name, body),
                ..
            },
        ] = list[0].first.commands.as_slice()
        {
            self.functions
                .insert(Rc::clone(name), (Rc::clone(body), "environment".into()));
            self.exported_functions.insert(Rc::clone(name));
        }
    }

    fn set_default(&mut self, name: &str, value: &[u8]) {
        if self.variables.text(name).is_none() {
            self.variables.exact_mut(name).value = Value::Text(value.to_vec());
        }
    }

    pub fn export(&mut self, name: &str, value: &[u8]) {
        let variable = self.variables.exact_mut(name);
        variable.value = Value::Text(value.to_vec());
        variable.is_exported = true;
    }

    /// Finds out the current directory. `PWD` is used if it is right, because of links.
    fn find_directory(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let known = self
            .variables
            .text("PWD")
            .map(<[u8]>::to_vec)
            .filter(|path| {
                let real = std::fs::metadata(".").map(|meta| (meta.dev(), meta.ino()));
                let named = std::fs::metadata(ristux_programs::path(path))
                    .map(|meta| (meta.dev(), meta.ino()));
                path.starts_with(b"/")
                    && matches!((real, named), (Ok(real), Ok(named)) if real == named)
            });
        let real = || std::env::current_dir().map(|path| path.into_os_string().into_vec());
        self.directory = known
            .or_else(|| real().ok())
            .unwrap_or_else(|| b"/".to_vec());
        let directory = self.directory.clone();
        self.export("PWD", &directory);
    }

    pub fn is(&self, setting: Setting) -> bool {
        self.settings & 1 << setting as u32 != 0
    }

    pub fn set(&mut self, setting: Setting, on: bool) {
        let bit = 1 << setting as u32;
        self.settings = if on {
            self.settings | bit
        } else {
            self.settings & !bit
        };
    }

    pub fn has(&self, extra: Extra) -> bool {
        self.extras & 1 << extra as u32 != 0
    }

    pub fn set_extra(&mut self, extra: Extra, on: bool) {
        let bit = 1 << extra as u32;
        self.extras = if on {
            self.extras | bit
        } else {
            self.extras & !bit
        };
    }

    /// The letters of `$-`.
    pub fn flags(&self) -> Vec<u8> {
        let is_on = |entry: &&(Setting, &str, u8)| entry.2 != b' ' && self.is(entry.0);
        let mut letters: Vec<u8> = SETTINGS.iter().filter(is_on).map(|entry| entry.2).collect();
        if self.is_interactive {
            letters.push(b'i');
        }
        letters.sort_by_key(|letter| (letter.is_ascii_uppercase(), *letter));
        if self.is_command {
            letters.push(b'c');
        }
        letters
    }

    /// The file that the commands are from, for messages.
    pub fn place_name(&self) -> Cow<'_, str> {
        match self.calls.last() {
            Some(call) if !self.is_interactive => call.source.as_ref().into(),
            _ => show(&self.name),
        }
    }

    /// Writes a message about something that went wrong.
    pub fn complain(&self, message: &str) {
        let name = self.place_name();
        let text = match self.is_interactive {
            true => format!("{}: {message}\n", name.trim_start_matches('-')),
            false => format!("{name}: line {}: {message}\n", self.line),
        };
        write_to(2, text.as_bytes());
    }

    /// The same, when the rest of the line cannot run.
    pub fn fail(&self, message: &str) -> Flow {
        self.complain(message);
        Flow::Discard(1)
    }

    /// The same, when a script cannot go on.
    pub fn give_up(&self, message: &str) -> Flow {
        self.complain(message);
        match self.is_interactive {
            true => Flow::Discard(1),
            false if self.is_command && self.subshells == 0 && !self.is(Setting::ErrExit) => {
                Flow::Exit(127)
            }
            false => Flow::Exit(1),
        }
    }

    /// Writes the output of a command that is part of the shell.
    pub fn print(&self, text: &[u8]) -> i32 {
        if write_to(1, text) {
            return 0;
        }
        self.complain(&format!("write error: {}", last_error()));
        1
    }

    /// Reads commands from a text, in the way that is set now.
    pub fn parser(&self, text: Vec<u8>, line: u32) -> Parser {
        let mut parser = Parser::new(text, line);
        self.set_up(&mut parser);
        parser
    }

    pub fn set_up(&self, parser: &mut Parser) {
        let uses_aliases = self.has(Extra::ExpandAliases) && !self.aliases.is_empty();
        let aliases = uses_aliases.then(|| Rc::clone(&self.aliases));
        parser.set_up(aliases, self.has(Extra::ExtGlob));
    }

    fn next_random(&mut self) -> u32 {
        // The generator of Park and Miller, with halves mixed as other shells do.
        let mut value = i64::from(self.random.max(1));
        value = 16807 * (value % 127_773) - 2836 * (value / 127_773);
        if value < 0 {
            value += 0x7fff_ffff;
        }
        self.random = value as u32;
        (self.random >> 16 ^ self.random & 0xffff) & 0x7fff
    }

    /// Brings variables up to date whose value changes by itself.
    fn refresh(&mut self, name: &str) {
        let text = |value: String| Value::Text(value.into_bytes());
        let list = |values: Vec<Vec<u8>>| Value::List((0..).zip(values).collect());
        let value = match name {
            "RANDOM" => text(self.next_random().to_string()),
            "SRANDOM" => {
                let mut bytes = [0_u8; 4];
                // SAFETY: The address and the length belong to the buffer.
                unsafe { libc::getrandom(bytes.as_mut_ptr().cast(), bytes.len(), 0) };
                text(u32::from_ne_bytes(bytes).to_string())
            }
            "SECONDS" => text((self.seconds + self.started.elapsed().as_secs() as i64).to_string()),
            "LINENO" => text(self.line.to_string()),
            "BASHPID" => text(std::process::id().to_string()),
            "BASH_SUBSHELL" => text(self.subshells.to_string()),
            "BASH_COMMAND" => Value::Text(self.command.to_vec()),
            "EPOCHSECONDS" | "EPOCHREALTIME" => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                match name {
                    "EPOCHSECONDS" => text(now.as_secs().to_string()),
                    _ => text(format!("{}.{:06}", now.as_secs(), now.subsec_micros())),
                }
            }
            "PIPESTATUS" => list(
                self.pipe_status
                    .iter()
                    .map(|status| status.to_string().into_bytes())
                    .collect(),
            ),
            "DIRSTACK" => {
                let mut all = vec![self.directory.clone()];
                all.extend(self.directories.iter().rev().cloned());
                list(all)
            }
            "GROUPS" => {
                let mut groups = [0; 64];
                // SAFETY: The buffer has room for as many entries as it says.
                let count = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
                let groups = &groups[..count.max(0) as usize];
                list(
                    groups
                        .iter()
                        .map(|group| group.to_string().into_bytes())
                        .collect(),
                )
            }
            "FUNCNAME" if self.calls.iter().all(|call| !call.is_function) => Value::Unset,
            "FUNCNAME" | "BASH_SOURCE" | "BASH_LINENO" => {
                let mut values: Vec<_> = self
                    .calls
                    .iter()
                    .rev()
                    .map(|call| match name {
                        "FUNCNAME" => call.name.as_bytes().to_vec(),
                        "BASH_LINENO" => call.line.to_string().into_bytes(),
                        _ => call.source.as_bytes().to_vec(),
                    })
                    .collect();
                if !self.is_command {
                    values.push(match name {
                        "FUNCNAME" => b"main".to_vec(),
                        "BASH_LINENO" => b"0".to_vec(),
                        _ => self.source.as_bytes().to_vec(),
                    });
                }
                list(values)
            }
            "SHELLOPTS" => {
                let names = SETTINGS
                    .iter()
                    .filter(|entry| self.is(entry.0))
                    .map(|entry| entry.1);
                text(names.collect::<Vec<_>>().join(":"))
            }
            "BASHOPTS" => {
                let names = EXTRAS
                    .iter()
                    .filter(|entry| self.has(entry.0))
                    .map(|entry| entry.1);
                text(names.collect::<Vec<_>>().join(":"))
            }
            _ => return,
        };
        self.variables.exact_mut(name).value = value;
    }

    /// Gives all variables that change by themselves the value of now.
    pub fn refresh_all(&mut self) {
        for name in DYNAMIC {
            self.refresh(name);
            let variable = self.variables.exact_mut(name);
            match *name {
                "BASHPID" | "RANDOM" | "SRANDOM" => variable.is_integer = true,
                "BASHOPTS" | "SHELLOPTS" => variable.is_readonly = true,
                _ => {}
            }
        }
    }

    /// The value of a variable, also of one that changes by itself.
    /// The parts of a time, in the zone that the exported variable `TZ` names.
    pub fn local_time(&mut self, time: i64) -> libc::tm {
        let zone = self.variable("TZ").filter(|zone| zone.is_exported);
        let zone = zone.and_then(Variable::text).map(<[u8]>::to_vec);
        // SAFETY: the shell has no other threads.
        unsafe {
            match zone {
                Some(zone) => std::env::set_var("TZ", std::ffi::OsStr::from_bytes(&zone)),
                None => std::env::remove_var("TZ"),
            }
        }
        ristux_programs::dates::parts(time, false)
    }

    pub fn variable(&mut self, name: &str) -> Option<&Variable> {
        if name.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
            self.refresh(name);
        }
        self.variables
            .get(name)
            .filter(|variable| !matches!(variable.value, Value::Unset))
    }

    pub fn text_of(&mut self, name: &str) -> Vec<u8> {
        self.variable(name)
            .and_then(Variable::text)
            .unwrap_or_default()
            .to_vec()
    }

    pub fn separators(&self) -> &[u8] {
        self.variables.text("IFS").unwrap_or(b" \t\n")
    }

    /// Calculates an expression whose variables were replaced already.
    pub fn calculate(&mut self, text: &[u8]) -> Run<i64> {
        arithmetic::calculate(text, self, 0).map_err(|message| self.fail(&message))
    }

    /// What the text between `[` and `]` means for this variable.
    pub fn key(&mut self, name: &str, index: &[u8]) -> Result<Key, String> {
        if let Some(Variable {
            value: Value::Map(_),
            ..
        }) = self.variables.get(name)
        {
            return Ok(Key::Text(index.to_vec()));
        }
        let number = arithmetic::calculate(index, self, 0)?;
        if number >= 0 {
            return Ok(Key::Number(number));
        }
        // Counted from the end.
        let last = match self.variable(name).map(|variable| &variable.value) {
            Some(Value::List(list)) => list.last_key_value().map_or(-1, |(key, _)| *key),
            Some(Value::Text(_)) => 0,
            _ => -1,
        };
        match last + 1 + number {
            number if number >= 0 => Ok(Key::Number(number)),
            _ => Err(format!("{name}[{}]: bad array subscript", show(index))),
        }
    }

    pub fn element(&mut self, name: &str, key: &Key) -> Option<Vec<u8>> {
        match (&self.variable(name)?.value, key) {
            (Value::Text(text), Key::Number(0)) => Some(text.clone()),
            (Value::List(list), Key::Number(number)) => list.get(number).cloned(),
            (Value::Map(map), Key::Text(key)) => map.get(key).cloned(),
            _ => None,
        }
    }

    /// Changes a variable, or one element of it.
    pub fn assign(
        &mut self,
        name: &str,
        key: Option<&Key>,
        value: Vec<u8>,
        appends: bool,
    ) -> Result<(), String> {
        let mut key = key.cloned();
        let mut resolved = self.variables.resolve(name);
        // A name such as `a[1]` can be meant by `declare -n`.
        if let Some(at) = resolved.find('[') {
            let index = resolved.as_bytes()[at + 1..]
                .strip_suffix(b"]")
                .unwrap_or_default()
                .to_vec();
            resolved = resolved[..at].into();
            key = Some(self.key(&resolved, &index)?);
        }
        let name = &*resolved;
        let exports = self.is(Setting::AllExport);
        let old = self.variables.exact(name);
        if old.is_some_and(|old| old.is_readonly) {
            return Err(format!("{name}: readonly variable"));
        }
        let (is_integer, is_lower, is_upper) = old.map_or((false, false, false), |old| {
            (old.is_integer, old.is_lower, old.is_upper)
        });
        let mut value = value;
        if is_integer {
            let mut number = arithmetic::calculate(&value, self, 0)?;
            if appends {
                let old = match &key {
                    Some(key) => self.element(name, key),
                    None => self.variables.text(name).map(<[u8]>::to_vec),
                };
                number =
                    number.wrapping_add(arithmetic::calculate(&old.unwrap_or_default(), self, 0)?);
            }
            value = number.to_string().into_bytes();
        }
        let appends = appends && !is_integer;
        if is_lower {
            value = show(&value).to_lowercase().into_bytes();
        } else if is_upper {
            value = show(&value).to_uppercase().into_bytes();
        }
        let add = |old: Option<&Vec<u8>>, value: Vec<u8>| match old {
            Some(old) if appends => [old.as_slice(), &value].concat(),
            _ => value,
        };
        let variable = self.variables.exact_mut(name);
        variable.is_exported |= exports;
        variable.is_bare = false;
        match (&mut variable.value, key) {
            (Value::List(list), key) => {
                let number = match key {
                    Some(Key::Number(number)) => number,
                    _ => 0,
                };
                let value = add(list.get(&number), value);
                list.insert(number, value);
            }
            (Value::Map(map), key) => {
                let key = match key {
                    Some(Key::Text(key)) => key,
                    Some(Key::Number(number)) => number.to_string().into_bytes(),
                    None => b"0".to_vec(),
                };
                let value = add(map.get(&key), value);
                map.set(&key, value);
            }
            (old, Some(Key::Number(number))) => {
                let mut list = BTreeMap::new();
                if let Value::Text(text) = old {
                    list.insert(0, std::mem::take(text));
                }
                let value = add(list.get(&number), value);
                list.insert(number, value);
                *old = Value::List(list);
            }
            (old, _) => {
                let text = match old {
                    Value::Text(text) => Some(&*text),
                    _ => None,
                };
                *old = Value::Text(add(text, value));
            }
        }
        self.noticed(name);
        Ok(())
    }

    /// Does what follows from new values of some variables.
    fn noticed(&mut self, name: &str) {
        let number = |shell: &Self| {
            shell
                .variables
                .text(name)
                .and_then(|text| show(text).trim().parse::<i64>().ok())
        };
        match name {
            "RANDOM" => self.random = number(self).unwrap_or(0) as u32,
            "SECONDS" => {
                self.seconds = number(self).unwrap_or(0);
                self.started = Instant::now();
            }
            "OPTIND" => self.option_place = (number(self).unwrap_or(1), 0),
            _ => {}
        }
    }

    /// The same as `assign`, for a value that cannot be refused with a reason to go on.
    pub fn set_text(&mut self, name: &str, value: &[u8]) -> Run<()> {
        self.assign(name, None, value.to_vec(), false)
            .map_err(|message| self.fail(&message))
    }

    pub fn set_list(&mut self, name: &str, values: Vec<Vec<u8>>) -> Run<()> {
        let name = self.variables.resolve(name);
        let variable = self.variables.exact_mut(&name);
        if variable.is_readonly {
            return Err(self.fail(&format!("{name}: readonly variable")));
        }
        variable.value = Value::List((0..).zip(values).collect());
        Ok(())
    }

    /// The value of what a text such as `name` or `name[index]` names.
    pub fn target_text(&mut self, target: &[u8]) -> Run<Vec<u8>> {
        let Some((name, index)) = self.target(target)? else {
            return Ok(Vec::new());
        };
        let Some(index) = index else {
            return Ok(self.text_of(&name));
        };
        let key = self
            .key(&name, &index)
            .map_err(|message| self.fail(&message))?;
        Ok(self.element(&name, &key).unwrap_or_default())
    }

    /// Splits text such as `name[index]`. What stands in the brackets is expanded.
    pub fn target(&mut self, text: &[u8]) -> Run<Option<(Rc<str>, Option<Vec<u8>>)>> {
        let len = name_len(text);
        let name: Rc<str> = show(&text[..len]).into();
        let index = match &text[len..] {
            _ if len == 0 => return Ok(None),
            [] => return Ok(Some((name, None))),
            [b'[', index @ .., b']'] if !index.is_empty() => index,
            _ => return Ok(None),
        };
        if matches!(index, b"@" | b"*") {
            return Ok(Some((name, Some(index.to_vec()))));
        }
        let word = Parser::new(index.to_vec(), self.line).index_word(index.to_vec());
        let word = word.map_err(|_| self.fail(&format!("{}: bad array subscript", show(text))))?;
        Ok(Some((name, Some(self.text(&word)?))))
    }

    /// Changes what a text such as `name` or `name[index]` names.
    pub fn assign_target(&mut self, target: &[u8], value: Vec<u8>) -> Run<()> {
        let Some((name, index)) = self.target(target)? else {
            return Err(self.fail(&format!("`{}': not a valid identifier", show(target))));
        };
        let key = index.map(|index| self.key(&name, &index)).transpose();
        key.and_then(|key| self.assign(&name, key.as_ref(), value, false))
            .map_err(|message| self.fail(&message))
    }
}

impl arithmetic::Access for Shell {
    fn get(&mut self, name: &str, index: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let value = match index {
            None => self
                .variable(name)
                .map(|variable| variable.text().unwrap_or_default().to_vec()),
            Some(index) => {
                let key = self.key(name, index)?;
                self.element(name, &key)
            }
        };
        if value.is_none() && self.is(Setting::NoUnset) {
            return Err(format!("{name}: unbound variable"));
        }
        Ok(value.unwrap_or_default())
    }

    fn set(&mut self, name: &str, index: Option<&[u8]>, value: i64) -> Result<(), String> {
        let key = index.map(|index| self.key(name, index)).transpose()?;
        self.assign(name, key.as_ref(), value.to_string().into_bytes(), false)
    }
}
