#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::{
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};
use ristux_userland::sys;

const PS1: &[u8] = b"$ ";
const FD_STDIN: i32 = 0;
const FD_STDOUT: i32 = 1;
const FD_STDERR: i32 = 2;
const TIOCGPGRP: usize = 0x540f;
const TIOCSPGRP: usize = 0x5410;
const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TIOCGWINSZ: usize = 0x5413;
const TERMIOS_SIZE: usize = 60;
const TERMIOS_LFLAG: usize = 12;
const TERMIOS_CC: usize = 17;
const VTIME: usize = 5;
const VMIN: usize = 6;
const ISIG: u32 = 0x0001;
const ICANON: u32 = 0x0002;
const ECHO: u32 = 0x0008;
const IEXTEN: u32 = 0x8000;
const WNOHANG: i32 = 1;
const WUNTRACED: i32 = 2;
const STOPPED_STATUS: i32 = 0x7f;
const SIGCONT: u8 = 18;
const SIGTTIN: u8 = 21;
/// Keys and job control send these, and a shell at a terminal outlives them.
const TERMINAL_SIGNALS: [usize; 5] = [2, 3, 20, 21, 22];
/// The first two of them, which background commands of a script do not get either.
const KEY_SIGNALS: [usize; 2] = [2, 3];
const DEFAULT_ACTION: usize = 0;
const IGNORE: usize = 1;

/// Whether each job is a group of its own that can have the terminal. Scripts leave
/// their commands in the group of the script instead.
static HAS_JOB_CONTROL: AtomicBool = AtomicBool::new(false);
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const SERIAL_LOG_PATH: &[u8] = b"/dev/serial";
const HISTORY_LIMIT: usize = 64;

const BUILTIN_NAMES: [&[u8]; 18] = [
    b"exit", b"cd", b".", b"source", b"return", b"unset", b"export", b"read", b"shift", b"set",
    b"jobs", b"fg", b"bg", b"command", b":", b"type", b"umask", b"ulimit",
];

#[derive(Clone, Copy, Eq, PartialEq)]
enum JobState {
    Running,
    Stopped,
}

struct Job {
    id: usize,
    /// Process group of the whole pipeline, so that keys like Ctrl-C reach all of it.
    group: isize,
    /// Those that have not ended, in the order of the pipeline.
    pids: Vec<isize>,
    /// Exit status of the last command of the pipeline, once it ended.
    status: i32,
    command: Vec<u8>,
    state: JobState,
}

enum ForegroundResult {
    Exited(i32),
    Stopped(u8),
}

#[derive(Clone)]
struct EnvVar {
    name: Vec<u8>,
    value: Vec<u8>,
}

#[derive(Clone)]
struct FunctionDef {
    name: Vec<u8>,
    body: Vec<Vec<u8>>,
}

#[derive(Clone)]
struct ShellEnv {
    vars: Vec<EnvVar>,
    positionals: Vec<Vec<u8>>,
    loop_signal: Option<LoopSignal>,
    return_status: Option<i32>,
    functions: Vec<FunctionDef>,
    stdin_pending: Vec<u8>,
}

#[derive(Clone)]
struct Stage {
    argv: Vec<Vec<u8>>,
    assignments: Vec<EnvVar>,
    redirs: Vec<Redirection>,
}

struct LexToken {
    bytes: Vec<u8>,
    has_unquoted_glob: bool,
    /// A number directly before `<` or `>`, which names a descriptor.
    names_fd: bool,
}

#[derive(Clone)]
enum Redirection {
    Open {
        fd: i32,
        path: Vec<u8>,
        write: bool,
        append: bool,
    },
    Dup {
        fd: i32,
        target: i32,
    },
}

#[derive(Clone, Copy)]
enum ListOp {
    Always,
    And,
    Or,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LoopSignal {
    Break,
    Continue,
}

struct ListCommand {
    op: ListOp,
    bytes: Vec<u8>,
}

struct EnvBackup {
    name: Vec<u8>,
    value: Option<Vec<u8>>,
}

impl ShellEnv {
    fn new() -> Self {
        let mut env = Self {
            vars: Vec::new(),
            positionals: Vec::new(),
            loop_signal: None,
            return_status: None,
            functions: Vec::new(),
            stdin_pending: Vec::new(),
        };
        if sys::getuid() == 0 {
            env.set(b"USER", b"root");
            env.set(b"HOME", b"/root");
        } else {
            env.set(b"USER", b"alice");
            env.set(b"HOME", b"/home/alice");
        }
        env.set(b"PATH", b"/bin");
        env.set(b"SHELL", b"/bin/sh");
        env.set(b"PS1", PS1);
        env
    }

    fn from_envp(inherited: &[Vec<u8>]) -> Self {
        let mut env = Self::new();
        for entry in inherited {
            let Some(eq) = entry.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            if valid_name(&entry[..eq]) {
                env.set(&entry[..eq], &entry[eq + 1..]);
            }
        }
        env
    }

    fn get(&self, name: &[u8]) -> Option<&[u8]> {
        self.vars
            .iter()
            .find(|var| var.name.as_slice() == name)
            .map(|var| var.value.as_slice())
    }

    fn set(&mut self, name: &[u8], value: &[u8]) {
        if let Some(var) = self.vars.iter_mut().find(|var| var.name.as_slice() == name) {
            var.value.clear();
            var.value.extend_from_slice(value);
            return;
        }
        self.vars.push(EnvVar {
            name: name.to_vec(),
            value: value.to_vec(),
        });
    }

    fn unset(&mut self, name: &[u8]) {
        if let Some(index) = self.vars.iter().position(|var| var.name.as_slice() == name) {
            self.vars.remove(index);
        }
    }

    fn assignment(&mut self, token: &[u8]) -> bool {
        let Some(assignment) = parse_assignment(token) else {
            return false;
        };
        self.set(&assignment.name, &assignment.value);
        true
    }

    fn entries(&self) -> Vec<Vec<u8>> {
        env_entries_from_vars(&self.vars)
    }

    fn entries_with_assignments(&self, assignments: &[EnvVar]) -> Vec<Vec<u8>> {
        if assignments.is_empty() {
            return self.entries();
        }
        let mut vars = self.vars.clone();
        for assignment in assignments {
            if let Some(var) = vars
                .iter_mut()
                .find(|var| var.name.as_slice() == assignment.name.as_slice())
            {
                var.value.clear();
                var.value.extend_from_slice(&assignment.value);
            } else {
                vars.push(assignment.clone());
            }
        }
        env_entries_from_vars(&vars)
    }

    fn assignment_value<'a>(&'a self, assignments: &'a [EnvVar], name: &[u8]) -> Option<&'a [u8]> {
        assignments
            .iter()
            .rev()
            .find(|assignment| assignment.name.as_slice() == name)
            .map(|assignment| assignment.value.as_slice())
            .or_else(|| self.get(name))
    }

    fn apply_assignments(&mut self, assignments: &[EnvVar]) -> Vec<EnvBackup> {
        let mut backups = Vec::new();
        for assignment in assignments {
            if !backups
                .iter()
                .any(|backup: &EnvBackup| backup.name.as_slice() == assignment.name.as_slice())
            {
                backups.push(EnvBackup {
                    name: assignment.name.clone(),
                    value: self.get(&assignment.name).map(<[u8]>::to_vec),
                });
            }
            self.set(&assignment.name, &assignment.value);
        }
        backups
    }

    fn restore_assignments(&mut self, backups: Vec<EnvBackup>) {
        for backup in backups.into_iter().rev() {
            if let Some(value) = backup.value {
                self.set(&backup.name, &value);
            } else {
                self.unset(&backup.name);
            }
        }
    }
}

fn env_entries_from_vars(vars: &[EnvVar]) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(vars.len());
    for var in vars {
        let mut entry = Vec::with_capacity(var.name.len() + var.value.len() + 2);
        entry.extend_from_slice(&var.name);
        entry.push(b'=');
        entry.extend_from_slice(&var.value);
        entry.push(0);
        out.push(entry);
    }
    out
}

impl ShellEnv {
    fn set_positionals(&mut self, arg0: &[u8], args: &[&[u8]]) {
        self.positionals.clear();
        self.positionals.push(arg0.to_vec());
        for arg in args {
            self.positionals.push((*arg).to_vec());
        }
    }

    fn replace_positionals(&mut self, args: &[Vec<u8>]) {
        let arg0 = self
            .positionals
            .first()
            .cloned()
            .unwrap_or_else(|| b"sh".to_vec());
        self.positionals.clear();
        self.positionals.push(arg0);
        for arg in args {
            self.positionals.push(arg.clone());
        }
    }

    fn shift_positionals(&mut self, count: usize) -> bool {
        if count > self.positional_count() {
            return false;
        }
        let end = 1 + count;
        self.positionals.drain(1..end);
        true
    }

    fn positional(&self, index: usize) -> Option<&[u8]> {
        self.positionals.get(index).map(Vec::as_slice)
    }

    fn positional_count(&self) -> usize {
        self.positionals.len().saturating_sub(1)
    }

    fn joined_positionals(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (index, arg) in self.positionals.iter().skip(1).enumerate() {
            if index != 0 {
                out.push(b' ');
            }
            out.extend_from_slice(arg);
        }
        out
    }

    fn set_function(&mut self, name: &[u8], body: &[Vec<u8>]) {
        if let Some(function) = self
            .functions
            .iter_mut()
            .find(|function| function.name.as_slice() == name)
        {
            function.body = body.to_vec();
            return;
        }
        self.functions.push(FunctionDef {
            name: name.to_vec(),
            body: body.to_vec(),
        });
    }

    fn function_body(&self, name: &[u8]) -> Option<Vec<Vec<u8>>> {
        self.functions
            .iter()
            .find(|function| function.name.as_slice() == name)
            .map(|function| function.body.clone())
    }

    fn unset_function(&mut self, name: &[u8]) {
        if let Some(index) = self
            .functions
            .iter()
            .position(|function| function.name.as_slice() == name)
        {
            self.functions.remove(index);
        }
    }
}

impl Stage {
    fn new() -> Self {
        Self {
            argv: Vec::new(),
            assignments: Vec::new(),
            redirs: Vec::new(),
        }
    }

    fn has_stdin_redirect(&self) -> bool {
        self.redirs.iter().any(|redir| match redir {
            Redirection::Open { fd, .. } | Redirection::Dup { fd, .. } => *fd == FD_STDIN,
        })
    }
}

fn valid_name(name: &[u8]) -> bool {
    let Some((&first, rest)) = name.split_first() else {
        return false;
    };
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    rest.iter().all(|b| *b == b'_' || b.is_ascii_alphanumeric())
}

fn parse_assignment(token: &[u8]) -> Option<EnvVar> {
    let eq = token.iter().position(|byte| *byte == b'=')?;
    if !valid_name(&token[..eq]) {
        return None;
    }
    Some(EnvVar {
        name: token[..eq].to_vec(),
        value: token[eq + 1..].to_vec(),
    })
}

fn cstr(s: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s);
    v.push(0);
    v
}

fn parse_status(bytes: &[u8]) -> Option<i32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0i32;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .saturating_mul(10)
            .saturating_add((byte - b'0') as i32);
    }
    Some(value & 0xff)
}

fn parse_usize(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
    }
    Some(value)
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn read_line_buffered(fd: i32, pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut line: Vec<u8> = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        if let Some(pos) = pending.iter().position(|&b| b == b'\n') {
            line.extend_from_slice(&pending[..pos]);
            pending.drain(..=pos);
            return Some(line);
        }
        if !pending.is_empty() {
            line.extend_from_slice(pending);
            pending.clear();
        }
        let n = sys::read(fd, &mut buf);
        if n < 0 {
            return None;
        }
        if n == 0 && line.is_empty() {
            return None;
        }
        if n == 0 {
            return Some(line);
        }
        pending.extend_from_slice(&buf[..n as usize]);
    }
}

fn read_file(path: &[u8]) -> Option<Vec<u8>> {
    let path = cstr(path);
    let fd = sys::open(path.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = sys::read(fd as i32, &mut buf);
        if n < 0 {
            let _ = sys::close(fd as i32);
            return None;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = sys::close(fd as i32);
    Some(out)
}

fn push_list_command(out: &mut Vec<ListCommand>, cur: &mut Vec<u8>, op: ListOp) {
    if !trim_ascii(cur).is_empty() {
        out.push(ListCommand {
            op,
            bytes: core::mem::take(cur),
        });
    } else {
        cur.clear();
    }
}

fn split_command_list(line: &[u8]) -> Vec<ListCommand> {
    let mut out: Vec<ListCommand> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut quote = 0u8;
    let mut escaped = false;
    let mut next_op = ListOp::Always;
    let mut i = 0usize;
    while i < line.len() {
        let b = line[i];
        if escaped {
            cur.push(b);
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' && quote != b'\'' {
            cur.push(b);
            escaped = true;
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' if quote == 0 => {
                quote = b;
                cur.push(b);
            }
            b if quote == b => {
                quote = 0;
                cur.push(b);
            }
            b';' if quote == 0 => {
                push_list_command(&mut out, &mut cur, next_op);
                next_op = ListOp::Always;
            }
            b'&' if quote == 0 && i + 1 < line.len() && line[i + 1] == b'&' => {
                push_list_command(&mut out, &mut cur, next_op);
                next_op = ListOp::And;
                i += 1;
            }
            b'|' if quote == 0 && i + 1 < line.len() && line[i + 1] == b'|' => {
                push_list_command(&mut out, &mut cur, next_op);
                next_op = ListOp::Or;
                i += 1;
            }
            _ => cur.push(b),
        }
        i += 1;
    }
    push_list_command(&mut out, &mut cur, next_op);
    out
}

fn split_pipeline(line: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut quote = 0u8;
    let mut escaped = false;
    for &b in line {
        if escaped {
            cur.push(b);
            escaped = false;
            continue;
        }
        if b == b'\\' && quote != b'\'' {
            cur.push(b);
            escaped = true;
            continue;
        }
        match b {
            b'\'' | b'"' if quote == 0 => {
                quote = b;
                cur.push(b);
            }
            b if quote == b => {
                quote = 0;
                cur.push(b);
            }
            b'|' if quote == 0 => {
                out.push(core::mem::take(&mut cur));
            }
            _ => cur.push(b),
        }
    }
    out.push(cur);
    out
}

fn expand_tilde(token: Vec<u8>, env: &ShellEnv) -> Vec<u8> {
    let home = env.get(b"HOME").unwrap_or(b"/");
    if token.as_slice() == b"~" {
        return home.to_vec();
    }
    if token.starts_with(b"~/") {
        let mut out = Vec::with_capacity(home.len() + token.len() - 1);
        out.extend_from_slice(home);
        out.extend_from_slice(&token[1..]);
        return out;
    }
    token
}

fn split_glob_path(token: &[u8]) -> (Vec<u8>, Vec<u8>, &[u8]) {
    if let Some(pos) = token.iter().rposition(|&b| b == b'/') {
        let dir = if pos == 0 {
            b"/".to_vec()
        } else {
            token[..pos].to_vec()
        };
        let mut prefix = token[..=pos].to_vec();
        if prefix.is_empty() {
            prefix.extend_from_slice(b"./");
        }
        (dir, prefix, &token[pos + 1..])
    } else {
        (b".".to_vec(), Vec::new(), token)
    }
}

fn glob_match(pattern: &[u8], name: &[u8]) -> bool {
    if name.starts_with(b".") && !pattern.starts_with(b".") {
        return false;
    }

    let mut p = 0usize;
    let mut n = 0usize;
    let mut star: Option<usize> = None;
    let mut retry = 0usize;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = n;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            retry += 1;
            n = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn expand_glob(token: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (dir, prefix, pattern) = split_glob_path(token);
    if pattern.is_empty() {
        return None;
    }
    let dir_path = cstr(&dir);
    let fd = sys::open(dir_path.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return None;
    }

    let mut matches: Vec<Vec<u8>> = Vec::new();
    let mut storage = [0u8; 512];
    loop {
        let nread = sys::getdents64(fd as i32, &mut storage);
        if nread < 0 {
            let _ = sys::close(fd as i32);
            return None;
        }
        if nread == 0 {
            break;
        }
        let mut offset = 0usize;
        while offset + 19 <= nread as usize {
            let reclen = u16::from_le_bytes([storage[offset + 16], storage[offset + 17]]) as usize;
            if reclen == 0 || offset + reclen > nread as usize {
                break;
            }
            let name_start = offset + 19;
            let name_end = storage[name_start..offset + reclen]
                .iter()
                .position(|&b| b == 0)
                .map(|pos| name_start + pos)
                .unwrap_or(offset + reclen);
            let name = &storage[name_start..name_end];
            if glob_match(pattern, name) {
                let mut matched = Vec::with_capacity(prefix.len() + name.len());
                matched.extend_from_slice(&prefix);
                matched.extend_from_slice(name);
                matches.push(matched);
            }
            offset += reclen;
        }
    }
    let _ = sys::close(fd as i32);

    if matches.is_empty() {
        None
    } else {
        matches.sort();
        Some(matches)
    }
}

fn expand_argv_token(token: LexToken, env: &ShellEnv) -> Vec<Vec<u8>> {
    let bytes = expand_tilde(token.bytes, env);
    if token.has_unquoted_glob {
        if let Some(matches) = expand_glob(&bytes) {
            return matches;
        }
    }
    vec![bytes]
}

fn parse_redirect_fd(token: &[u8]) -> Option<i32> {
    if token.len() == 1 && token[0].is_ascii_digit() {
        let fd = (token[0] - b'0') as i32;
        if fd <= FD_STDERR {
            return Some(fd);
        }
    }
    None
}

fn find_command_substitution_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut quote = 0u8;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != b'\'' {
            escaped = true;
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' if quote == 0 => quote = byte,
            b if quote == b => quote = 0,
            b'$' if quote != b'\'' && bytes.get(index + 1) == Some(&b'(') => {
                depth += 1;
                index += 1;
            }
            b')' if quote == 0 => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn find_arithmetic_expansion_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    if bytes.get(index + 1) == Some(&b')') {
                        return Some(index);
                    }
                } else {
                    depth -= 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn find_backtick_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'`' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn find_braced_parameter_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'}' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn expand_substitution_command(command: &[u8], env: &ShellEnv, last_status: i32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut quote = 0u8;
    let mut escaped = false;
    let mut index = 0usize;
    while index < command.len() {
        let byte = command[index];
        if escaped {
            out.push(byte);
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != b'\'' {
            out.push(byte);
            escaped = true;
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' if quote == 0 => {
                quote = byte;
                out.push(byte);
            }
            b if quote == b => {
                quote = 0;
                out.push(byte);
            }
            b'$' if quote != b'\'' => {
                push_var_expansion(&mut out, command, &mut index, env, last_status);
            }
            _ => out.push(byte),
        }
        index += 1;
    }
    out
}

fn run_command_substitution(command: &[u8], env: &ShellEnv, last_status: i32) -> Vec<u8> {
    let mut fds = [0i32; 2];
    if sys::pipe(fds.as_mut_ptr()) < 0 {
        return Vec::new();
    }
    let pid = sys::fork();
    if pid == 0 {
        end_job_control();
        sys::close(fds[0]);
        sys::dup2(fds[1], FD_STDOUT);
        sys::close(fds[1]);

        let command = expand_substitution_command(command, env, last_status);
        let mut sub_env = env.clone();
        sub_env.stdin_pending.clear();
        let mut jobs = Vec::new();
        let mut next_job_id = 1usize;
        let status = run_line(
            &command,
            &mut jobs,
            &mut next_job_id,
            &mut sub_env,
            last_status,
        );
        sys::exit(status);
    }
    sys::close(fds[1]);
    if pid < 0 {
        sys::close(fds[0]);
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        let n = sys::read(fds[0], &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    sys::close(fds[0]);
    let mut status = 0i32;
    let _ = sys::wait4(pid, &mut status as *mut i32, 0, 0);
    while out.last() == Some(&b'\n') {
        out.pop();
    }
    out
}

struct ArithmeticParser<'a> {
    bytes: &'a [u8],
    index: usize,
    env: &'a ShellEnv,
}

impl<'a> ArithmeticParser<'a> {
    fn new(bytes: &'a [u8], env: &'a ShellEnv) -> Self {
        Self {
            bytes,
            index: 0,
            env,
        }
    }

    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.index)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.index += 1;
        }
    }

    fn parse_expression(&mut self) -> Option<i64> {
        let mut value = self.parse_term()?;
        loop {
            self.skip_ws();
            match self.bytes.get(self.index).copied() {
                Some(b'+') => {
                    self.index += 1;
                    value = value.checked_add(self.parse_term()?)?;
                }
                Some(b'-') => {
                    self.index += 1;
                    value = value.checked_sub(self.parse_term()?)?;
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_term(&mut self) -> Option<i64> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_ws();
            match self.bytes.get(self.index).copied() {
                Some(b'*') => {
                    self.index += 1;
                    value = value.checked_mul(self.parse_unary()?)?;
                }
                Some(b'/') => {
                    self.index += 1;
                    let rhs = self.parse_unary()?;
                    if rhs == 0 {
                        return None;
                    }
                    value = value.checked_div(rhs)?;
                }
                Some(b'%') => {
                    self.index += 1;
                    let rhs = self.parse_unary()?;
                    if rhs == 0 {
                        return None;
                    }
                    value = value.checked_rem(rhs)?;
                }
                _ => return Some(value),
            }
        }
    }

    fn parse_unary(&mut self) -> Option<i64> {
        self.skip_ws();
        match self.bytes.get(self.index).copied() {
            Some(b'+') => {
                self.index += 1;
                self.parse_unary()
            }
            Some(b'-') => {
                self.index += 1;
                self.parse_unary()?.checked_neg()
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Option<i64> {
        self.skip_ws();
        match self.bytes.get(self.index).copied()? {
            b'(' => {
                self.index += 1;
                let value = self.parse_expression()?;
                self.skip_ws();
                if self.bytes.get(self.index) != Some(&b')') {
                    return None;
                }
                self.index += 1;
                Some(value)
            }
            byte if byte.is_ascii_digit() => self.parse_number(),
            byte if byte == b'_' || byte.is_ascii_alphabetic() => self.parse_variable(),
            _ => None,
        }
    }

    fn parse_number(&mut self) -> Option<i64> {
        let start = self.index;
        while self
            .bytes
            .get(self.index)
            .is_some_and(|byte| byte.is_ascii_digit())
        {
            self.index += 1;
        }
        parse_i64(&self.bytes[start..self.index])
    }

    fn parse_variable(&mut self) -> Option<i64> {
        let start = self.index;
        self.index += 1;
        while self
            .bytes
            .get(self.index)
            .is_some_and(|byte| *byte == b'_' || byte.is_ascii_alphanumeric())
        {
            self.index += 1;
        }
        let Some(value) = self.env.get(&self.bytes[start..self.index]) else {
            return Some(0);
        };
        Some(parse_i64(value).unwrap_or(0))
    }
}

fn parse_i64(bytes: &[u8]) -> Option<i64> {
    if bytes.is_empty() {
        return None;
    }
    let mut index = 0usize;
    let mut neg = false;
    if bytes[index] == b'+' || bytes[index] == b'-' {
        neg = bytes[index] == b'-';
        index += 1;
    }
    if index >= bytes.len() {
        return None;
    }
    let mut value = 0i64;
    while index < bytes.len() {
        let byte = bytes[index];
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as i64)?;
        index += 1;
    }
    if neg {
        value.checked_neg()
    } else {
        Some(value)
    }
}

fn eval_arithmetic_expression(bytes: &[u8], env: &ShellEnv) -> Option<i64> {
    let mut parser = ArithmeticParser::new(bytes, env);
    let value = parser.parse_expression()?;
    parser.skip_ws();
    if parser.index == bytes.len() {
        Some(value)
    } else {
        None
    }
}

fn lookup_parameter_value(name: &[u8], env: &ShellEnv, last_status: i32) -> Option<Vec<u8>> {
    match name {
        b"?" => Some(last_status.to_string().into_bytes()),
        b"#" => Some(env.positional_count().to_string().into_bytes()),
        b"@" | b"*" => Some(env.joined_positionals()),
        _ if name.iter().all(u8::is_ascii_digit) => {
            env.positional(parse_usize(name)?).map(<[u8]>::to_vec)
        }
        _ if valid_name(name) => env.get(name).map(<[u8]>::to_vec),
        _ => None,
    }
}

fn split_parameter_operator(body: &[u8]) -> (&[u8], Option<(u8, bool, &[u8])>) {
    let mut index = 0usize;
    while index < body.len() {
        if body[index] == b':' && index + 1 < body.len() {
            let op = body[index + 1];
            if op == b'-' || op == b'+' {
                return (&body[..index], Some((op, true, &body[index + 2..])));
            }
        } else if body[index] == b'-' || body[index] == b'+' {
            return (
                &body[..index],
                Some((body[index], false, &body[index + 1..])),
            );
        }
        index += 1;
    }
    (body, None)
}

fn expand_inline_bytes(bytes: &[u8], env: &ShellEnv, last_status: i32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'$' => push_var_expansion(&mut out, bytes, &mut index, env, last_status),
            b'`' => {
                if let Some(end) = find_backtick_end(bytes, index + 1) {
                    let expanded =
                        run_command_substitution(&bytes[index + 1..end], env, last_status);
                    out.extend_from_slice(&expanded);
                    index = end;
                } else {
                    out.push(b'`');
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    out
}

fn expand_braced_parameter(body: &[u8], env: &ShellEnv, last_status: i32) -> Option<Vec<u8>> {
    let (name, operator) = split_parameter_operator(body);
    if name.is_empty() {
        return None;
    }
    let value = lookup_parameter_value(name, env, last_status);
    let is_set = value.is_some();
    let is_empty = value.as_ref().is_none_or(Vec::is_empty);
    match operator {
        None => Some(value.unwrap_or_default()),
        Some((b'-', use_empty, word)) => {
            if !is_set || use_empty && is_empty {
                Some(expand_inline_bytes(word, env, last_status))
            } else {
                Some(value.unwrap_or_default())
            }
        }
        Some((b'+', use_empty, word)) => {
            if is_set && (!use_empty || !is_empty) {
                Some(expand_inline_bytes(word, env, last_status))
            } else {
                Some(Vec::new())
            }
        }
        _ => None,
    }
}

fn push_var_expansion(
    out: &mut Vec<u8>,
    bytes: &[u8],
    index: &mut usize,
    env: &ShellEnv,
    last_status: i32,
) {
    if *index + 1 >= bytes.len() {
        out.push(b'$');
        return;
    }
    let next = bytes[*index + 1];
    if next == b'(' {
        if bytes.get(*index + 2) == Some(&b'(') {
            if let Some(end) = find_arithmetic_expansion_end(bytes, *index + 3) {
                let value = eval_arithmetic_expression(&bytes[*index + 3..end], env).unwrap_or(0);
                out.extend_from_slice(value.to_string().as_bytes());
                *index = end + 1;
            } else {
                out.push(b'$');
            }
            return;
        }
        if let Some(end) = find_command_substitution_end(bytes, *index + 2) {
            let expanded = run_command_substitution(&bytes[*index + 2..end], env, last_status);
            out.extend_from_slice(&expanded);
            *index = end;
        } else {
            out.push(b'$');
        }
        return;
    }
    if next == b'{' {
        if let Some(end) = find_braced_parameter_end(bytes, *index + 2) {
            if let Some(expanded) =
                expand_braced_parameter(&bytes[*index + 2..end], env, last_status)
            {
                out.extend_from_slice(&expanded);
                *index = end;
            } else {
                out.push(b'$');
            }
        } else {
            out.push(b'$');
        }
        return;
    }
    if next == b'?' {
        out.extend_from_slice(last_status.to_string().as_bytes());
        *index += 1;
        return;
    }
    if next == b'#' {
        out.extend_from_slice(env.positional_count().to_string().as_bytes());
        *index += 1;
        return;
    }
    if next.is_ascii_digit() {
        if let Some(value) = env.positional((next - b'0') as usize) {
            out.extend_from_slice(value);
        }
        *index += 1;
        return;
    }
    if !(next == b'_' || next.is_ascii_alphabetic()) {
        out.push(b'$');
        return;
    }
    let start = *index + 1;
    let mut end = start + 1;
    while end < bytes.len() && (bytes[end] == b'_' || bytes[end].is_ascii_alphanumeric()) {
        end += 1;
    }
    if let Some(value) = env.get(&bytes[start..end]) {
        out.extend_from_slice(value);
    }
    *index = end - 1;
}

fn push_token(tokens: &mut Vec<LexToken>, cur: &mut Vec<u8>, has_unquoted_glob: &mut bool) {
    if !cur.is_empty() {
        tokens.push(LexToken {
            bytes: core::mem::take(cur),
            has_unquoted_glob: *has_unquoted_glob,
            names_fd: false,
        });
        *has_unquoted_glob = false;
    }
}

fn lex_segment(segment: &[u8], env: &ShellEnv, last_status: i32) -> Vec<LexToken> {
    let mut tokens: Vec<LexToken> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut has_unquoted_glob = false;
    let mut quote = 0u8;
    let mut i = 0;
    while i < segment.len() {
        let b = segment[i];
        if quote != b'\'' && b == b'\\' && i + 1 < segment.len() {
            i += 1;
            cur.push(segment[i]);
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' if quote == 0 => {
                quote = b;
            }
            b if quote == b => {
                quote = 0;
            }
            b'$' if quote != b'\'' => {
                push_var_expansion(&mut cur, segment, &mut i, env, last_status)
            }
            b'`' if quote != b'\'' => {
                if let Some(end) = find_backtick_end(segment, i + 1) {
                    let expanded = run_command_substitution(&segment[i + 1..end], env, last_status);
                    cur.extend_from_slice(&expanded);
                    i = end;
                } else {
                    cur.push(b'`');
                }
            }
            b' ' | b'\t' if quote == 0 => {
                push_token(&mut tokens, &mut cur, &mut has_unquoted_glob);
            }
            b'<' | b'>' if quote == 0 => {
                let is_adjacent = !cur.is_empty();
                push_token(&mut tokens, &mut cur, &mut has_unquoted_glob);
                if let Some(before) = tokens.last_mut() {
                    before.names_fd = is_adjacent;
                }
                if b == b'>' && i + 1 < segment.len() && segment[i + 1] == b'>' {
                    tokens.push(LexToken {
                        bytes: b">>".to_vec(),
                        has_unquoted_glob: false,
                        names_fd: false,
                    });
                    i += 1;
                } else {
                    tokens.push(LexToken {
                        bytes: vec![b],
                        has_unquoted_glob: false,
                        names_fd: false,
                    });
                }
            }
            b'&' if quote == 0 => {
                push_token(&mut tokens, &mut cur, &mut has_unquoted_glob);
                tokens.push(LexToken {
                    bytes: vec![b],
                    has_unquoted_glob: false,
                    names_fd: false,
                });
            }
            b'*' | b'?' if quote == 0 => {
                has_unquoted_glob = true;
                cur.push(b);
            }
            _ => cur.push(b),
        }
        i += 1;
    }
    push_token(&mut tokens, &mut cur, &mut has_unquoted_glob);
    tokens
}

fn parse_stage(segment: &[u8], env: &mut ShellEnv, last_status: i32) -> (Stage, bool) {
    let mut stage = Stage::new();
    let mut background = false;

    let mut tokens = lex_segment(segment, env, last_status);

    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].bytes.as_slice() == b"&" && i + 1 == tokens.len() {
            background = true;
            i += 1;
            continue;
        }
        let mut redir_fd = None;
        let mut redir_op_index = i;
        if let Some(fd) =
            parse_redirect_fd(tokens[i].bytes.as_slice()).filter(|_| tokens[i].names_fd)
        {
            if i + 1 < tokens.len() && matches!(tokens[i + 1].bytes.as_slice(), b"<" | b">" | b">>")
            {
                redir_fd = Some(fd);
                redir_op_index = i + 1;
            }
        }
        let op = tokens[redir_op_index].bytes.as_slice();
        if matches!(op, b"<" | b">" | b">>") {
            let read_redirect = op == b"<";
            let append_redirect = op == b">>";
            let fd = redir_fd.unwrap_or(if read_redirect { FD_STDIN } else { FD_STDOUT });
            let next = redir_op_index + 1;
            if next < tokens.len() && tokens[next].bytes.as_slice() == b"&" {
                if next + 1 < tokens.len() {
                    if let Some(target) = parse_redirect_fd(tokens[next + 1].bytes.as_slice()) {
                        stage.redirs.push(Redirection::Dup { fd, target });
                        i = next + 2;
                        continue;
                    }
                }
            } else if next < tokens.len() {
                stage.redirs.push(Redirection::Open {
                    fd,
                    path: expand_tilde(core::mem::take(&mut tokens[next].bytes), env),
                    write: !read_redirect,
                    append: append_redirect,
                });
                i = next + 1;
                continue;
            }
        }
        if stage.argv.is_empty() {
            if let Some(assignment) = parse_assignment(tokens[i].bytes.as_slice()) {
                stage.assignments.push(assignment);
                i += 1;
                continue;
            }
        }
        let token = LexToken {
            bytes: core::mem::take(&mut tokens[i].bytes),
            has_unquoted_glob: tokens[i].has_unquoted_glob,
            names_fd: false,
        };
        for tok in expand_argv_token(token, env) {
            if !tok.is_empty() {
                stage.argv.push(tok);
            }
        }
        i += 1;
    }

    (stage, background)
}

fn write_number(fd: i32, value: isize) {
    let text = value.to_string();
    let _ = sys::write(fd, text.as_bytes());
}

fn has_job_control() -> bool {
    HAS_JOB_CONTROL.load(Ordering::Relaxed)
}

fn set_tty_foreground(pgrp: isize) {
    if has_job_control() {
        let raw = pgrp as u32;
        let _ = sys::ioctl(FD_STDIN, TIOCSPGRP, &raw as *const u32 as usize);
    }
}

fn set_actions(signals: &[usize], action: usize) {
    for signal in signals {
        let _ = sys::rt_sigaction(*signal, action);
    }
}

/// Takes the terminal for a shell that somebody types to.
fn start_job_control() {
    // One that was started in the background stops here until it may use the terminal.
    const ATTEMPTS: usize = 10;
    for _ in 0..ATTEMPTS {
        let mut foreground = 0u32;
        if sys::ioctl(FD_STDIN, TIOCGPGRP, &raw mut foreground as usize) < 0 {
            return;
        }
        if foreground as isize == sys::getpgrp() {
            break;
        }
        let _ = sys::kill(0, SIGTTIN);
    }
    set_actions(&TERMINAL_SIGNALS, IGNORE);
    let _ = sys::setpgid(0, 0);
    HAS_JOB_CONTROL.store(true, Ordering::Relaxed);
    set_tty_foreground(sys::getpgrp());
}

/// For a process that the shell started, which has to obey the terminal again.
fn end_job_control() {
    if HAS_JOB_CONTROL.swap(false, Ordering::Relaxed) {
        set_actions(&TERMINAL_SIGNALS, DEFAULT_ACTION);
    }
}

/// Collects the processes of a job that ended, and waits for the others unless
/// `flags` say otherwise.
fn wait_job(job: &mut Job, flags: i32) -> ForegroundResult {
    while let Some(pid) = job.pids.first().copied() {
        let mut status: i32 = 0;
        let waited = sys::wait4(pid, &raw mut status, flags, 0);
        if waited == 0 {
            break;
        }
        if waited > 0 && (status & 0xff) == STOPPED_STATUS {
            job.state = JobState::Stopped;
            return ForegroundResult::Stopped(((status >> 8) & 0xff) as u8);
        }
        job.status = if waited > 0 {
            sys::exit_code(status)
        } else {
            1
        };
        job.pids.remove(0);
    }
    ForegroundResult::Exited(job.status)
}

/// Lets a job have the terminal until it ends or stops.
fn run_in_foreground(mut job: Job, jobs: &mut Vec<Job>) -> i32 {
    let shell_group = sys::getpgrp();
    set_tty_foreground(job.group);
    if job.state == JobState::Stopped {
        continue_job(&job);
        job.state = JobState::Running;
    }
    // Without job control, a script stops together with its commands.
    let flags = if has_job_control() { WUNTRACED } else { 0 };
    let result = wait_job(&mut job, flags);
    set_tty_foreground(shell_group);
    match result {
        ForegroundResult::Exited(status) => {
            const ENDED_BY_CTRL_C: i32 = 128 + 2;
            if status == ENDED_BY_CTRL_C && has_job_control() {
                // The terminal has shown only `^C`.
                let _ = sys::write(FD_STDOUT, b"\n");
            }
            status
        }
        ForegroundResult::Stopped(signal) => {
            print_job(&job);
            jobs.push(job);
            stopped_status(signal)
        }
    }
}

/// Reports the background jobs that ended.
fn report_ended_jobs(jobs: &mut Vec<Job>) {
    jobs.retain_mut(|job| {
        if job.state == JobState::Running {
            let _ = wait_job(job, WUNTRACED | WNOHANG);
        }
        if job.pids.is_empty() {
            let id = job.id.to_string();
            let line = [b"[", id.as_bytes(), b"] Done ", &job.command, b"\n"].concat();
            let _ = write_all(FD_STDOUT, &line);
        }
        !job.pids.is_empty()
    });
}

fn print_job(job: &Job) {
    let _ = sys::write(FD_STDOUT, b"[");
    write_number(FD_STDOUT, job.id as isize);
    let state: &[u8] = match job.state {
        JobState::Running => b"] Running ",
        JobState::Stopped => b"] Stopped ",
    };
    let _ = sys::write(FD_STDOUT, state);
    let _ = sys::write(FD_STDOUT, &job.command);
    let _ = sys::write(FD_STDOUT, b"\n");
}

fn stopped_status(signal: u8) -> i32 {
    128 + signal as i32
}

fn continue_job(job: &Job) {
    let _ = sys::kill(-job.group, SIGCONT);
}

fn assign_read_fields(env: &mut ShellEnv, names: &[Vec<u8>], line: &[u8]) {
    if names.len() == 1 {
        env.set(&names[0], line);
        return;
    }
    let mut index = 0usize;
    for (name_index, name) in names.iter().enumerate() {
        while index < line.len() && line[index].is_ascii_whitespace() {
            index += 1;
        }
        if name_index + 1 == names.len() {
            let mut end = line.len();
            while end > index && line[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            env.set(name, &line[index..end]);
            return;
        }
        let start = index;
        while index < line.len() && !line[index].is_ascii_whitespace() {
            index += 1;
        }
        env.set(name, &line[start..index]);
    }
}

fn is_builtin_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"exit"
            | b"cd"
            | b"."
            | b"source"
            | b"return"
            | b"unset"
            | b"export"
            | b"read"
            | b"shift"
            | b"set"
            | b"jobs"
            | b"fg"
            | b"bg"
            | b"command"
            | b":"
            | b"type"
            | b"umask"
            | b"ulimit"
    )
}

/// The options of `ulimit`, what they limit with its unit in bytes, and the number of the
/// limit in the kernel.
const LIMITS: [(u8, &str, u64, i32); 15] = [
    (b'c', "core file size (blocks)", 512, 4),
    (b'd', "data seg size (kbytes)", 1024, 2),
    (b'e', "scheduling priority", 1, 13),
    (b'f', "file size (blocks)", 512, 1),
    (b'i', "pending signals", 1, 11),
    (b'l', "max locked memory (kbytes)", 1024, 8),
    (b'm', "max memory size (kbytes)", 1024, 5),
    (b'n', "open files", 1, 7),
    (b'q', "POSIX message queues (bytes)", 1, 12),
    (b'r', "real-time priority", 1, 14),
    (b's', "stack size (kbytes)", 1024, 3),
    (b't', "cpu time (seconds)", 1, 0),
    (b'u', "max user processes", 1, 6),
    (b'v', "virtual memory (kbytes)", 1024, 9),
    (b'x', "file locks", 1, 10),
];

/// Shows limits of the shell and what it starts, or changes one. Returns what to print.
fn ulimit(args: &[Vec<u8>]) -> Result<String, String> {
    const UNLIMITED: u64 = u64::MAX;

    let (mut highest, mut now, mut all) = (false, false, false);
    let mut chosen = Vec::new();
    let mut rest = args;
    while let Some((options, after)) = rest
        .split_first()
        .and_then(|(first, after)| Some((first.strip_prefix(b"-")?, after)))
    {
        rest = after;
        for option in options {
            match option {
                b'H' => highest = true,
                b'S' => now = true,
                b'a' => all = true,
                letter => match LIMITS.iter().find(|limit| limit.0 == *letter) {
                    Some(limit) => chosen.push(limit),
                    None => return Err(format!("-{}: invalid option", char::from(*letter))),
                },
            }
        }
    }
    let get = |number: i32| {
        let mut limit = sys::Rlimit::default();
        match sys::getrlimit(number, &mut limit) {
            0 => Ok(limit),
            _ => Err(String::from("cannot read the limit")),
        }
    };
    if chosen.is_empty() {
        chosen.extend(LIMITS.iter().filter(|limit| all || limit.0 == b'f'));
    }

    if let Some(value) = rest.first() {
        let [(_, name, unit, number)] = chosen[..] else {
            return Err(String::from("only one limit can be changed at a time"));
        };
        let mut limit = get(*number)?;
        let text = String::from_utf8_lossy(value);
        let value = match &*text {
            "unlimited" => UNLIMITED,
            "hard" => limit.max,
            "soft" => limit.cur,
            _ => text
                .parse::<u64>()
                .ok()
                .and_then(|value| value.checked_mul(*unit))
                .ok_or_else(|| format!("{text}: invalid number"))?,
        };
        // Without an option, both.
        if highest || !now {
            limit.max = value;
        }
        if now || !highest {
            limit.cur = value;
        }
        return match sys::setrlimit(*number, &limit) {
            0 => Ok(String::new()),
            -1 => Err(format!(
                "{name}: cannot change limit: Operation not permitted"
            )),
            _ => Err(format!("{name}: cannot change limit: Invalid argument")),
        };
    }

    let mut out = String::new();
    for (letter, name, unit, number) in &chosen {
        let limit = get(*number)?;
        let value = if highest && !now {
            limit.max
        } else {
            limit.cur
        };
        if chosen.len() > 1 {
            out.push_str(&format!("{name:<30} (-{}) ", char::from(*letter)));
        }
        match value {
            UNLIMITED => out.push_str("unlimited\n"),
            value => out.push_str(&format!("{}\n", value / unit)),
        }
    }
    Ok(out)
}

fn append_path_candidate(out: &mut Vec<u8>, dir: &[u8], name: &[u8]) {
    if dir.is_empty() {
        out.extend_from_slice(name);
        return;
    }
    out.extend_from_slice(dir);
    if !dir.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
}

fn external_command_path_with_assignments(
    name: &[u8],
    env: &ShellEnv,
    assignments: &[EnvVar],
) -> Option<Vec<u8>> {
    if name.contains(&b'/') {
        let path = cstr(name);
        let fd = sys::open(path.as_ptr(), O_RDONLY, 0);
        if fd >= 0 {
            let _ = sys::close(fd as i32);
            return Some(name.to_vec());
        }
        return None;
    }
    let path_env = env
        .assignment_value(assignments, b"PATH")
        .unwrap_or(b"/bin");
    for dir in path_env.split(|byte| *byte == b':') {
        let mut path = Vec::with_capacity(dir.len() + name.len() + 2);
        append_path_candidate(&mut path, dir, name);
        let path_c = cstr(&path);
        let fd = sys::open(path_c.as_ptr(), O_RDONLY, 0);
        if fd >= 0 {
            let _ = sys::close(fd as i32);
            return Some(path);
        }
    }
    None
}

fn external_command_path(name: &[u8], env: &ShellEnv) -> Option<Vec<u8>> {
    external_command_path_with_assignments(name, env, &[])
}

fn external_command_exists(name: &[u8], env: &ShellEnv) -> bool {
    external_command_path(name, env).is_some()
}

#[derive(Clone)]
struct CompletionCandidate {
    replacement: Vec<u8>,
    display: Vec<u8>,
    is_dir: bool,
}

#[derive(Clone, Copy)]
enum CompletionKind {
    Command,
    Path,
}

struct CompletionContext<'a> {
    token_start: usize,
    token: &'a [u8],
    kind: CompletionKind,
}

struct PromptTerminal {
    original: [u8; TERMIOS_SIZE],
}

enum PromptKey {
    Byte(u8),
    Backspace,
    Clear,
    Delete,
    DeleteToEnd,
    DeleteToStart,
    DeleteWord,
    Down,
    End,
    Enter,
    Home,
    Left,
    Right,
    Tab,
    Up,
}

impl PromptTerminal {
    fn enter() -> Option<Self> {
        let mut original = [0u8; TERMIOS_SIZE];
        if sys::ioctl(FD_STDIN, TCGETS, original.as_mut_ptr() as usize) < 0 {
            return None;
        }

        let mut raw = original;
        let lflag = read_u32(&raw, TERMIOS_LFLAG) & !(ISIG | ICANON | ECHO | IEXTEN);
        set_u32(&mut raw, TERMIOS_LFLAG, lflag);
        raw[TERMIOS_CC + VMIN] = 0;
        raw[TERMIOS_CC + VTIME] = 1;
        if sys::ioctl(FD_STDIN, TCSETS, raw.as_ptr() as usize) < 0 {
            return None;
        }
        Some(Self { original })
    }
}

impl Drop for PromptTerminal {
    fn drop(&mut self) {
        let _ = sys::ioctl(FD_STDIN, TCSETS, self.original.as_ptr() as usize);
    }
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn set_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_all(fd: i32, mut bytes: &[u8]) -> bool {
    while !bytes.is_empty() {
        let n = sys::write(fd, bytes);
        if n <= 0 {
            return false;
        }
        bytes = &bytes[n as usize..];
    }
    true
}

/// Copies a command to the serial log, for tests that started the kernel with
/// `log=input`.
fn log_interactive_line(line: &[u8]) {
    let options = read_file(b"/proc/cmdline").unwrap_or_default();
    let is_wanted = options
        .split(|byte| byte.is_ascii_whitespace())
        .any(|option| option == b"log=input");
    if line.is_empty() || !is_wanted {
        return;
    }
    let path = cstr(SERIAL_LOG_PATH);
    let fd = sys::open(path.as_ptr(), O_WRONLY, 0);
    if fd < 0 {
        return;
    }
    let _ = write_all(fd as i32, b"TTY canonical line ready: ");
    let _ = write_all(fd as i32, line);
    let _ = write_all(fd as i32, b"\n");
    let _ = sys::close(fd as i32);
}

fn update_completion_state(token: &[u8], expect_command: &mut bool, expect_redir_path: &mut bool) {
    if token.is_empty() {
        return;
    }
    if *expect_redir_path {
        *expect_redir_path = false;
        return;
    }
    if *expect_command && parse_assignment(token).is_some() {
        return;
    }
    *expect_command = false;
}

fn completion_context(line: &[u8]) -> CompletionContext<'_> {
    let mut quote = 0u8;
    let mut escaped = false;
    let mut in_token = false;
    let mut token_start = line.len();
    let mut expect_command = true;
    let mut expect_redir_path = false;
    let mut index = 0usize;

    while index < line.len() {
        let byte = line[index];
        if escaped {
            escaped = false;
            if !in_token {
                in_token = true;
                token_start = index;
            }
            index += 1;
            continue;
        }
        if byte == b'\\' && quote != b'\'' {
            escaped = true;
            if !in_token {
                in_token = true;
                token_start = index;
            }
            index += 1;
            continue;
        }
        if quote != 0 {
            if byte == quote {
                quote = 0;
            }
            if !in_token {
                in_token = true;
                token_start = index;
            }
            index += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = byte;
                if !in_token {
                    in_token = true;
                    token_start = index;
                }
            }
            b' ' | b'\t' => {
                if in_token {
                    update_completion_state(
                        &line[token_start..index],
                        &mut expect_command,
                        &mut expect_redir_path,
                    );
                    in_token = false;
                }
                token_start = index + 1;
            }
            b'<' | b'>' => {
                if in_token {
                    update_completion_state(
                        &line[token_start..index],
                        &mut expect_command,
                        &mut expect_redir_path,
                    );
                    in_token = false;
                }
                expect_redir_path = true;
                token_start = index + 1;
                if byte == b'>' && line.get(index + 1) == Some(&b'>') {
                    index += 1;
                    token_start = index + 1;
                }
            }
            b';' | b'|' | b'&' => {
                if in_token {
                    update_completion_state(
                        &line[token_start..index],
                        &mut expect_command,
                        &mut expect_redir_path,
                    );
                    in_token = false;
                }
                expect_command = true;
                expect_redir_path = false;
                token_start = index + 1;
                if (byte == b'|' || byte == b'&') && line.get(index + 1) == Some(&byte) {
                    index += 1;
                    token_start = index + 1;
                }
            }
            _ => {
                if !in_token {
                    in_token = true;
                    token_start = index;
                }
            }
        }
        index += 1;
    }

    let token = if in_token {
        &line[token_start..]
    } else {
        token_start = line.len();
        &line[line.len()..]
    };
    let kind = if expect_redir_path || token.contains(&b'/') || !expect_command {
        CompletionKind::Path
    } else {
        CompletionKind::Command
    };
    CompletionContext {
        token_start,
        token,
        kind,
    }
}

fn stat_mode(path: &[u8]) -> Option<u32> {
    let path_c = cstr(path);
    let mut stat_buf = [0u8; 144];
    let rc = unsafe {
        sys::syscall2(
            sys::NR_STAT,
            path_c.as_ptr() as usize,
            stat_buf.as_mut_ptr() as usize,
        )
    };
    if rc < 0 {
        None
    } else {
        Some(u32::from_le_bytes([
            stat_buf[24],
            stat_buf[25],
            stat_buf[26],
            stat_buf[27],
        ]))
    }
}

fn path_is_dir(path: &[u8]) -> bool {
    stat_mode(path).is_some_and(|mode| mode & S_IFMT == S_IFDIR)
}

fn join_dir_entry(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir == b"/" {
        let mut out = Vec::with_capacity(name.len() + 1);
        out.push(b'/');
        out.extend_from_slice(name);
        return out;
    }
    let mut out = Vec::with_capacity(dir.len() + name.len() + 1);
    out.extend_from_slice(dir);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

fn read_dir_names(path: &[u8]) -> Option<Vec<Vec<u8>>> {
    let path_c = cstr(path);
    let fd = sys::open(path_c.as_ptr(), O_RDONLY, 0);
    if fd < 0 {
        return None;
    }

    let mut out = Vec::new();
    let mut storage = [0u8; 1024];
    loop {
        let nread = sys::getdents64(fd as i32, &mut storage);
        if nread < 0 {
            let _ = sys::close(fd as i32);
            return None;
        }
        if nread == 0 {
            break;
        }
        let mut offset = 0usize;
        while offset + 19 <= nread as usize {
            let reclen = u16::from_le_bytes([storage[offset + 16], storage[offset + 17]]) as usize;
            if reclen == 0 || offset + reclen > nread as usize {
                break;
            }
            let name_start = offset + 19;
            let name_end = storage[name_start..offset + reclen]
                .iter()
                .position(|&byte| byte == 0)
                .map(|pos| name_start + pos)
                .unwrap_or(offset + reclen);
            let name = &storage[name_start..name_end];
            if !name.is_empty() {
                out.push(name.to_vec());
            }
            offset += reclen;
        }
    }
    let _ = sys::close(fd as i32);
    out.sort();
    Some(out)
}

fn push_completion_candidate(
    out: &mut Vec<CompletionCandidate>,
    replacement: Vec<u8>,
    is_dir: bool,
) {
    if out
        .iter()
        .any(|candidate| candidate.replacement.as_slice() == replacement.as_slice())
    {
        return;
    }
    let mut display = replacement.clone();
    if is_dir {
        display.push(b'/');
    }
    out.push(CompletionCandidate {
        replacement,
        display,
        is_dir,
    });
}

fn command_completion_candidates(prefix: &[u8], env: &ShellEnv) -> Vec<CompletionCandidate> {
    let mut out = Vec::new();
    for name in BUILTIN_NAMES {
        if name.starts_with(prefix) {
            push_completion_candidate(&mut out, name.to_vec(), false);
        }
    }
    for function in &env.functions {
        if function.name.starts_with(prefix) {
            push_completion_candidate(&mut out, function.name.clone(), false);
        }
    }
    let path_env = env.get(b"PATH").unwrap_or(b"/bin");
    for dir in path_env.split(|byte| *byte == b':') {
        let dir_path: &[u8] = if dir.is_empty() { b"." } else { dir };
        let Some(names) = read_dir_names(dir_path) else {
            continue;
        };
        for name in names {
            if !name.starts_with(prefix) {
                continue;
            }
            let path = join_dir_entry(dir_path, &name);
            if !path_is_dir(&path) {
                push_completion_candidate(&mut out, name, false);
            }
        }
    }
    out.sort_by(|left, right| left.display.cmp(&right.display));
    out
}

fn split_completion_path(path: &[u8]) -> (Vec<u8>, Vec<u8>, &[u8]) {
    if let Some(pos) = path.iter().rposition(|&byte| byte == b'/') {
        let dir = if pos == 0 {
            b"/".to_vec()
        } else {
            path[..pos].to_vec()
        };
        let prefix = path[..=pos].to_vec();
        (dir, prefix, &path[pos + 1..])
    } else {
        (b".".to_vec(), Vec::new(), path)
    }
}

fn path_completion_candidates(token: &[u8], env: &ShellEnv) -> Vec<CompletionCandidate> {
    let expanded = expand_tilde(token.to_vec(), env);
    let (dir, replacement_prefix, name_prefix) = split_completion_path(&expanded);
    let Some(names) = read_dir_names(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in names {
        if name.starts_with(b".") && !name_prefix.starts_with(b".") {
            continue;
        }
        if !name.starts_with(name_prefix) {
            continue;
        }
        let path = join_dir_entry(&dir, &name);
        let mut replacement = replacement_prefix.clone();
        replacement.extend_from_slice(&name);
        push_completion_candidate(&mut out, replacement, path_is_dir(&path));
    }
    out.sort_by(|left, right| left.display.cmp(&right.display));
    out
}

fn completion_candidates(ctx: &CompletionContext<'_>, env: &ShellEnv) -> Vec<CompletionCandidate> {
    if ctx.token.starts_with(b"$") {
        return Vec::new();
    }
    match ctx.kind {
        CompletionKind::Command => command_completion_candidates(ctx.token, env),
        CompletionKind::Path => path_completion_candidates(ctx.token, env),
    }
}

fn common_replacement(candidates: &[CompletionCandidate]) -> Vec<u8> {
    let Some(first) = candidates.first() else {
        return Vec::new();
    };
    let mut len = first.replacement.len();
    for candidate in &candidates[1..] {
        len = len.min(candidate.replacement.len());
        let mut index = 0usize;
        while index < len && first.replacement[index] == candidate.replacement[index] {
            index += 1;
        }
        len = index;
        if len == 0 {
            break;
        }
    }
    first.replacement[..len].to_vec()
}

/// The line being typed, as it is on the screen. It may cover several rows.
struct LineView<'a> {
    prompt: &'a [u8],
    columns: usize,
    /// Row of the cursor, counted from the one with the prompt.
    row: usize,
}

impl<'a> LineView<'a> {
    fn new(prompt: &'a [u8]) -> Self {
        let mut size = [0u8; 8];
        let known = sys::ioctl(FD_STDOUT, TIOCGWINSZ, size.as_mut_ptr() as usize) >= 0;
        let columns = usize::from(u16::from_le_bytes([size[2], size[3]]));
        Self {
            prompt,
            columns: if known && columns > 0 { columns } else { 80 },
            row: 0,
        }
    }

    /// Row and column after some text of the line.
    fn position(&self, text: &[u8]) -> (usize, usize) {
        let cells = display_width(self.prompt) + display_width(text);
        (cells / self.columns, cells % self.columns)
    }

    /// Terminals move to the next row only with the next character.
    fn wrap(&self, output: &mut Vec<u8>, text: &[u8]) {
        if self.position(text).1 == 0 && !text.is_empty() {
            output.extend_from_slice(b" \r");
        }
    }

    fn redraw(&mut self, line: &[u8], cursor: usize) {
        let mut output = Vec::new();
        move_cursor(&mut output, self.row, b'A');
        output.push(b'\r');
        output.extend_from_slice(self.prompt);
        output.extend_from_slice(line);
        self.wrap(&mut output, line);
        output.extend_from_slice(b"\x1b[J");
        let (row, column) = self.position(&line[..cursor]);
        if cursor < line.len() {
            move_cursor(&mut output, self.position(line).0 - row, b'A');
            output.push(b'\r');
            move_cursor(&mut output, column, b'C');
        }
        self.row = row;
        let _ = write_all(FD_STDOUT, &output);
    }

    /// Shows a byte that was added at the end of the line.
    fn append(&mut self, line: &[u8]) {
        let mut output = line[line.len() - 1..].to_vec();
        self.wrap(&mut output, line);
        self.row = self.position(line).0;
        let _ = write_all(FD_STDOUT, &output);
    }

    /// Goes below the line, for other output.
    fn leave(&mut self, line: &[u8], cursor: usize) {
        if cursor < line.len() {
            self.redraw(line, line.len());
        }
        let _ = write_all(FD_STDOUT, b"\n");
        self.row = 0;
    }
}

fn move_cursor(output: &mut Vec<u8>, count: usize, direction: u8) {
    if count > 0 {
        output.extend_from_slice(alloc::format!("\x1b[{count}").as_bytes());
        output.push(direction);
    }
}

/// Whether a byte belongs to the character before it, in UTF-8.
fn is_continuation(byte: u8) -> bool {
    byte & 0xc0 == 0x80
}

/// Cells that text takes on the last line that it covers.
fn display_width(text: &[u8]) -> usize {
    let start = text.iter().rposition(|byte| *byte == b'\n');
    let mut rest = &text[start.map_or(0, |newline| newline + 1)..];
    let mut width = 0;
    while let Some((byte, after)) = rest.split_first() {
        rest = after;
        if *byte == 0x1b && rest.first() == Some(&b'[') {
            // Colors take no space.
            let end = rest[1..]
                .iter()
                .position(|byte| (0x40..=0x7e).contains(byte));
            rest = end.map_or(&[], |end| &rest[end + 2..]);
        } else if *byte >= b' ' && !is_continuation(*byte) {
            width += 1;
        }
    }
    width
}

fn previous_char(line: &[u8], cursor: usize) -> usize {
    line[..cursor]
        .iter()
        .rposition(|byte| !is_continuation(*byte))
        .unwrap_or(0)
}

fn next_char(line: &[u8], cursor: usize) -> usize {
    let rest = line.get(cursor + 1..).unwrap_or_default();
    let more = rest.iter().take_while(|byte| is_continuation(**byte));
    (cursor + 1 + more.count()).min(line.len())
}

/// Where the word before the cursor begins.
fn previous_word(line: &[u8], cursor: usize) -> usize {
    let end = line[..cursor].iter().rposition(|byte| *byte != b' ');
    end.and_then(|end| line[..end].iter().rposition(|byte| *byte == b' '))
        .map_or(0, |space| space + 1)
}

fn replace_current_token(
    view: &mut LineView,
    line: &mut Vec<u8>,
    cursor: &mut usize,
    token_start: usize,
    replacement: &[u8],
) {
    line.drain(token_start..*cursor);
    for (offset, byte) in replacement.iter().copied().enumerate() {
        line.insert(token_start + offset, byte);
    }
    *cursor = token_start + replacement.len();
    view.redraw(line, *cursor);
}

fn print_completion_candidates(
    view: &mut LineView,
    line: &[u8],
    cursor: usize,
    candidates: &[CompletionCandidate],
) {
    view.leave(line, cursor);
    for (index, candidate) in candidates.iter().enumerate() {
        if index != 0 {
            let _ = write_all(FD_STDOUT, b"  ");
        }
        let _ = write_all(FD_STDOUT, &candidate.display);
    }
    let _ = write_all(FD_STDOUT, b"\n");
    view.redraw(line, cursor);
}

fn complete_line(line: &mut Vec<u8>, cursor: &mut usize, view: &mut LineView, env: &ShellEnv) {
    let ctx = completion_context(&line[..*cursor]);
    let candidates = completion_candidates(&ctx, env);
    if candidates.is_empty() {
        return;
    }
    if candidates.len() == 1 {
        let candidate = &candidates[0];
        let mut replacement = candidate.replacement.clone();
        replacement.push(if candidate.is_dir { b'/' } else { b' ' });
        replace_current_token(view, line, cursor, ctx.token_start, &replacement);
        return;
    }

    let common = common_replacement(&candidates);
    if common.len() > ctx.token.len() {
        replace_current_token(view, line, cursor, ctx.token_start, &common);
    } else {
        print_completion_candidates(view, line, *cursor, &candidates);
    }
}

/// Reads a single byte: the rest may be input for the command that this line
/// starts.
fn read_prompt_byte_once() -> Option<Option<u8>> {
    let mut byte = [0u8; 1];
    match sys::read(FD_STDIN, &mut byte) {
        n if n < 0 => None,
        0 => Some(None),
        _ => Some(Some(byte[0])),
    }
}

fn read_prompt_byte_blocking() -> Option<u8> {
    loop {
        match read_prompt_byte_once()? {
            Some(byte) => return Some(byte),
            None => {}
        }
    }
}

/// Reads the rest of a key that sends more than one byte. Unknown ones are
/// read to their end and ignored.
fn read_escape_key() -> Option<PromptKey> {
    let introducer = read_prompt_byte_once()??;
    if introducer != b'[' && introducer != b'O' {
        return None;
    }
    let mut number = 0usize;
    loop {
        let byte = read_prompt_byte_once()??;
        return match (byte, number) {
            (b'0'..=b'9', _) => {
                number = number.saturating_mul(10) + usize::from(byte - b'0');
                continue;
            }
            (b';', _) => {
                number = 0;
                continue;
            }
            (b'A', _) => Some(PromptKey::Up),
            (b'B', _) => Some(PromptKey::Down),
            (b'C', _) => Some(PromptKey::Right),
            (b'D', _) => Some(PromptKey::Left),
            (b'F', _) | (b'~', 4) => Some(PromptKey::End),
            (b'H', _) | (b'~', 1) => Some(PromptKey::Home),
            (b'~', 3) => Some(PromptKey::Delete),
            _ => None,
        };
    }
}

fn read_prompt_key() -> Option<PromptKey> {
    let byte = read_prompt_byte_blocking()?;
    match byte {
        b'\n' | b'\r' => Some(PromptKey::Enter),
        b'\t' => Some(PromptKey::Tab),
        0x08 | 0x7f => Some(PromptKey::Backspace),
        0x1b => read_escape_key(),
        0x01 => Some(PromptKey::Home),
        0x05 => Some(PromptKey::End),
        0x0b => Some(PromptKey::DeleteToEnd),
        0x0c => Some(PromptKey::Clear),
        0x15 => Some(PromptKey::DeleteToStart),
        0x17 => Some(PromptKey::DeleteWord),
        byte if byte >= 0x20 || byte == 0x03 || byte == 0x04 => Some(PromptKey::Byte(byte)),
        _ => None,
    }
}

/// Whether more was typed or pasted already, so that showing this can wait.
fn input_is_waiting() -> bool {
    let mut stdin = sys::PollFd {
        fd: FD_STDIN,
        events: sys::POLLIN,
        revents: 0,
    };
    sys::poll(&raw mut stdin, 1, 0) > 0
}

fn mark_history_edit(history_index: &mut usize, history_len: usize) {
    *history_index = history_len;
}

fn read_interactive_line(
    prompt: &[u8],
    env: &mut ShellEnv,
    history: &[Vec<u8>],
) -> Option<(Vec<u8>, bool)> {
    let Some(_terminal) = PromptTerminal::enter() else {
        let _ = write_all(FD_STDOUT, prompt);
        return read_line_buffered(FD_STDIN, &mut env.stdin_pending).map(|line| (line, false));
    };

    let _ = write_all(FD_STDOUT, prompt);
    let mut view = LineView::new(prompt);
    let mut line = Vec::new();
    let mut cursor = 0usize;
    let mut history_index = history.len();
    let mut draft = Vec::new();
    loop {
        let Some(key) = read_prompt_key() else {
            continue;
        };
        match key {
            PromptKey::Enter => {
                view.leave(&line, cursor);
                return Some((line, true));
            }
            PromptKey::Tab => {
                complete_line(&mut line, &mut cursor, &mut view, env);
                mark_history_edit(&mut history_index, history.len());
            }
            PromptKey::Backspace
            | PromptKey::Delete
            | PromptKey::DeleteToEnd
            | PromptKey::DeleteToStart
            | PromptKey::DeleteWord => {
                let range = match key {
                    PromptKey::Backspace => previous_char(&line, cursor)..cursor,
                    PromptKey::Delete => cursor..next_char(&line, cursor),
                    PromptKey::DeleteToEnd => cursor..line.len(),
                    PromptKey::DeleteToStart => 0..cursor,
                    _ => previous_word(&line, cursor)..cursor,
                };
                if !range.is_empty() {
                    cursor = range.start;
                    line.drain(range);
                    mark_history_edit(&mut history_index, history.len());
                    view.redraw(&line, cursor);
                }
            }
            PromptKey::Clear => {
                let _ = write_all(FD_STDOUT, b"\x1b[H\x1b[2J");
                view.row = 0;
                view.redraw(&line, cursor);
            }
            PromptKey::Left => {
                if cursor > 0 {
                    cursor = previous_char(&line, cursor);
                    view.redraw(&line, cursor);
                }
            }
            PromptKey::Right => {
                if cursor < line.len() {
                    cursor = next_char(&line, cursor);
                    view.redraw(&line, cursor);
                }
            }
            PromptKey::Home => {
                cursor = 0;
                view.redraw(&line, cursor);
            }
            PromptKey::End => {
                cursor = line.len();
                view.redraw(&line, cursor);
            }
            PromptKey::Up => {
                if history.is_empty() || history_index == 0 {
                    continue;
                }
                if history_index == history.len() {
                    draft = line.clone();
                }
                history_index -= 1;
                line = history[history_index].clone();
                cursor = line.len();
                view.redraw(&line, cursor);
            }
            PromptKey::Down => {
                if history_index >= history.len() {
                    continue;
                }
                history_index += 1;
                if history_index == history.len() {
                    line = draft.clone();
                } else {
                    line = history[history_index].clone();
                }
                cursor = line.len();
                view.redraw(&line, cursor);
            }
            PromptKey::Byte(0x03) => {
                let _ = write_all(FD_STDOUT, b"^C");
                view.leave(&line, cursor);
                return Some((Vec::new(), true));
            }
            PromptKey::Byte(0x04) => {
                if line.is_empty() {
                    return None;
                }
            }
            PromptKey::Byte(byte) => {
                line.insert(cursor, byte);
                cursor += 1;
                mark_history_edit(&mut history_index, history.len());
                if cursor == line.len() {
                    view.append(&line);
                } else if !input_is_waiting() {
                    view.redraw(&line, cursor);
                }
            }
        }
    }
}

fn print_command_resolution(name: &[u8], env: &ShellEnv) -> bool {
    if env.function_body(name).is_some() || is_builtin_name(name) {
        let _ = sys::write(FD_STDOUT, name);
        let _ = sys::write(FD_STDOUT, b"\n");
        return true;
    }
    if let Some(path) = external_command_path(name, env) {
        let _ = sys::write(FD_STDOUT, &path);
        let _ = sys::write(FD_STDOUT, b"\n");
        return true;
    }
    false
}

fn run_function(
    name: &[u8],
    args: &[Vec<u8>],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: i32,
) -> Option<i32> {
    let body = env.function_body(name)?;
    let saved_positionals = core::mem::take(&mut env.positionals);
    env.positionals.push(name.to_vec());
    for arg in args {
        env.positionals.push(arg.clone());
    }
    let mut status = last_status;
    let ok = execute_script_lines(&body, jobs, next_job_id, env, &mut status);
    env.positionals = saved_positionals;
    if let Some(return_status) = env.return_status.take() {
        return Some(return_status);
    }
    if ok {
        Some(status)
    } else {
        Some(status.max(1))
    }
}

fn save_redirect_fd(saved: &mut [i32; 3], fd: i32) -> bool {
    if !(FD_STDIN..=FD_STDERR).contains(&fd) {
        return false;
    }
    let index = fd as usize;
    if saved[index] == -2 {
        saved[index] = sys::dup(fd) as i32;
        return saved[index] >= 0;
    }
    true
}

fn restore_builtin_redirects(saved: [i32; 3]) {
    for (fd, saved_fd) in saved.iter().copied().enumerate() {
        if saved_fd >= 0 {
            let _ = sys::dup2(saved_fd, fd as i32);
            let _ = sys::close(saved_fd);
        }
    }
}

fn apply_redirections(stage: &Stage, mut saved: Option<&mut [i32; 3]>) -> Result<(), i32> {
    for redir in &stage.redirs {
        match redir {
            Redirection::Open {
                fd,
                path,
                write,
                append,
            } => {
                if let Some(saved_fds) = saved.as_deref_mut() {
                    if !save_redirect_fd(saved_fds, *fd) {
                        let _ = sys::write(FD_STDERR, b"sh: cannot save redirection\n");
                        return Err(1);
                    }
                }
                let opened = open_redirect(path, *write, *append);
                if opened < 0 {
                    let _ = sys::write(FD_STDERR, b"sh: cannot open redirection\n");
                    return Err(1);
                }
                let _ = sys::dup2(opened, *fd);
                let _ = sys::close(opened);
            }
            Redirection::Dup { fd, target } => {
                if let Some(saved_fds) = saved.as_deref_mut() {
                    if !save_redirect_fd(saved_fds, *fd) {
                        let _ = sys::write(FD_STDERR, b"sh: cannot save redirection\n");
                        return Err(1);
                    }
                }
                if sys::dup2(*target, *fd) < 0 {
                    let _ = sys::write(FD_STDERR, b"sh: cannot duplicate redirection\n");
                    return Err(1);
                }
            }
        }
    }
    Ok(())
}

fn apply_builtin_redirects(stage: &Stage) -> Result<[i32; 3], i32> {
    let mut saved = [-2, -2, -2];
    if let Err(status) = apply_redirections(stage, Some(&mut saved)) {
        restore_builtin_redirects(saved);
        return Err(status);
    }
    Ok(saved)
}

fn builtin_command(
    stage: &Stage,
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: i32,
) -> i32 {
    if stage.argv.is_empty() {
        return 0;
    }
    let cmd = stage.argv[0].as_slice();
    match cmd {
        b"exit" => {
            let status = match stage.argv.get(1) {
                None => last_status,
                Some(text) => parse_status(text).unwrap_or_else(|| {
                    let _ = sys::write(FD_STDERR, b"exit: not a number\n");
                    2
                }),
            };
            sys::exit(status);
        }
        b"cd" => {
            let target: &[u8] = if stage.argv.len() > 1 {
                stage.argv[1].as_slice()
            } else {
                env.get(b"HOME").unwrap_or(b"/")
            };
            let path = cstr(target);
            let rc = sys::chdir(path.as_ptr());
            if rc < 0 {
                let _ = sys::write(FD_STDERR, b"cd: failed\n");
                1
            } else {
                0
            }
        }
        b"." | b"source" => {
            if stage.argv.len() < 2 {
                let _ = sys::write(FD_STDERR, b"source: missing file\n");
                return 2;
            }
            let mut status = last_status;
            if run_script_file(&stage.argv[1], jobs, next_job_id, env, &mut status) {
                status
            } else if status != last_status {
                status
            } else {
                1
            }
        }
        b"return" => {
            let status = if let Some(arg) = stage.argv.get(1) {
                let Some(status) = parse_status(arg) else {
                    let _ = sys::write(FD_STDERR, b"return: bad status\n");
                    return 2;
                };
                status
            } else {
                last_status
            };
            env.return_status = Some(status);
            status
        }
        b"unset" => {
            let mut function_mode = false;
            let mut status = 0;
            for arg in &stage.argv[1..] {
                if arg.as_slice() == b"-f" {
                    function_mode = true;
                    continue;
                }
                if arg.as_slice() == b"-v" {
                    function_mode = false;
                    continue;
                }
                if !valid_name(arg) {
                    let _ = sys::write(FD_STDERR, b"unset: bad name\n");
                    status = 1;
                    continue;
                }
                if function_mode {
                    env.unset_function(arg);
                } else {
                    env.unset(arg);
                }
            }
            status
        }
        b"umask" => {
            let Some(text) = stage.argv.get(1) else {
                let mask = sys::umask(0) as u32;
                let _ = sys::umask(mask);
                let _ = write_all(1, format!("{mask:04o}\n").as_bytes());
                return 0;
            };
            let mask = core::str::from_utf8(text)
                .ok()
                .and_then(|text| u32::from_str_radix(text, 8).ok())
                .filter(|mask| *mask <= 0o777);
            let Some(mask) = mask else {
                let _ = sys::write(FD_STDERR, b"umask: invalid mask\n");
                return 1;
            };
            let _ = sys::umask(mask);
            0
        }
        b"ulimit" => match ulimit(&stage.argv[1..]) {
            Ok(text) => i32::from(!write_all(1, text.as_bytes())),
            Err(text) => {
                let _ = write_all(2, format!("ulimit: {text}\n").as_bytes());
                1
            }
        },
        b"type" => {
            if stage.argv.len() == 1 {
                return 0;
            }
            let mut status = 0;
            for arg in &stage.argv[1..] {
                if env.function_body(arg).is_some() {
                    let _ = sys::write(FD_STDOUT, arg);
                    let _ = sys::write(FD_STDOUT, b" is a function\n");
                } else if is_builtin_name(arg) {
                    let _ = sys::write(FD_STDOUT, arg);
                    let _ = sys::write(FD_STDOUT, b" is a shell builtin\n");
                } else if external_command_exists(arg, env) {
                    let _ = sys::write(FD_STDOUT, arg);
                    let _ = sys::write(FD_STDOUT, b" is ");
                    let path = external_command_path(arg, env).unwrap_or_default();
                    let _ = sys::write(FD_STDOUT, &path);
                    let _ = sys::write(FD_STDOUT, b"\n");
                } else {
                    let _ = sys::write(FD_STDERR, arg);
                    let _ = sys::write(FD_STDERR, b": not found\n");
                    status = 1;
                }
            }
            status
        }
        b"command" => {
            let mut index = 1usize;
            if stage
                .argv
                .get(index)
                .is_some_and(|arg| arg.as_slice() == b"-p")
            {
                index += 1;
            }
            if stage
                .argv
                .get(index)
                .is_some_and(|arg| arg.as_slice() == b"--")
            {
                index += 1;
            }
            if stage
                .argv
                .get(index)
                .is_some_and(|arg| arg.as_slice() == b"-v")
            {
                index += 1;
                let mut status = 0;
                for arg in &stage.argv[index..] {
                    if !print_command_resolution(arg, env) {
                        status = 1;
                    }
                }
                return status;
            }
            let _ = sys::write(FD_STDERR, b"command: only -v is supported\n");
            2
        }
        b"export" => {
            if stage.argv.len() == 1 {
                for var in &env.vars {
                    let _ = sys::write(FD_STDOUT, b"export ");
                    let _ = sys::write(FD_STDOUT, &var.name);
                    let _ = sys::write(FD_STDOUT, b"=");
                    let _ = sys::write(FD_STDOUT, &var.value);
                    let _ = sys::write(FD_STDOUT, b"\n");
                }
                return 0;
            }
            let mut status = 0;
            for arg in &stage.argv[1..] {
                if !env.assignment(arg) {
                    let _ = sys::write(FD_STDERR, b"export: bad assignment\n");
                    status = 1;
                }
            }
            status
        }
        b"read" => {
            let mut index = 1usize;
            if stage
                .argv
                .get(index)
                .is_some_and(|arg| arg.as_slice() == b"-r")
            {
                index += 1;
            }
            if stage
                .argv
                .get(index)
                .is_some_and(|arg| arg.as_slice() == b"--")
            {
                index += 1;
            }
            let names: Vec<Vec<u8>> = if index < stage.argv.len() {
                stage.argv[index..].to_vec()
            } else {
                vec![b"REPLY".to_vec()]
            };
            if names.iter().any(|name| !valid_name(name)) {
                let _ = sys::write(FD_STDERR, b"read: bad name\n");
                return 2;
            }
            let line = if stage.has_stdin_redirect() {
                let mut pending = Vec::new();
                read_line_buffered(FD_STDIN, &mut pending)
            } else {
                read_line_buffered(FD_STDIN, &mut env.stdin_pending)
            };
            let Some(line) = line else {
                return 1;
            };
            assign_read_fields(env, &names, &line);
            0
        }
        b"shift" => {
            let count = if let Some(arg) = stage.argv.get(1) {
                let Some(count) = parse_usize(arg) else {
                    let _ = sys::write(FD_STDERR, b"shift: bad count\n");
                    return 2;
                };
                count
            } else {
                1
            };
            if stage.argv.len() > 2 || !env.shift_positionals(count) {
                let _ = sys::write(FD_STDERR, b"shift: cannot shift\n");
                1
            } else {
                0
            }
        }
        b"set" => {
            if stage.argv.get(1).is_some_and(|arg| arg.as_slice() == b"--") {
                env.replace_positionals(&stage.argv[2..]);
                0
            } else if stage.argv.len() == 1 {
                for var in &env.vars {
                    let _ = sys::write(FD_STDOUT, &var.name);
                    let _ = sys::write(FD_STDOUT, b"=");
                    let _ = sys::write(FD_STDOUT, &var.value);
                    let _ = sys::write(FD_STDOUT, b"\n");
                }
                0
            } else {
                env.replace_positionals(&stage.argv[1..]);
                0
            }
        }
        b"jobs" => {
            for job in jobs.iter() {
                print_job(job);
            }
            0
        }
        b"fg" => {
            let Some(job) = jobs.pop() else {
                let _ = sys::write(FD_STDERR, b"fg: no current job\n");
                return 1;
            };
            run_in_foreground(job, jobs)
        }
        b"bg" => {
            if let Some(job) = jobs.last_mut() {
                if job.state == JobState::Stopped {
                    continue_job(job);
                    job.state = JobState::Running;
                }
                print_job(job);
                0
            } else {
                let _ = sys::write(FD_STDERR, b"bg: no current job\n");
                1
            }
        }
        b":" => 0,
        _ => 1,
    }
}

fn builtin(
    stage: &Stage,
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: i32,
) -> Option<i32> {
    if stage.argv.is_empty() {
        return Some(0);
    }
    if !is_builtin_name(&stage.argv[0]) {
        return None;
    }
    let saved = match apply_builtin_redirects(stage) {
        Ok(saved) => saved,
        Err(status) => return Some(status),
    };
    let status = builtin_command(stage, jobs, next_job_id, env, last_status);
    restore_builtin_redirects(saved);
    Some(status)
}

const O_RDONLY: i32 = 0;
const O_WRONLY: i32 = 1;
const O_CREAT: i32 = 0o100;
const O_TRUNC: i32 = 0o1000;
const O_APPEND: i32 = 0o2000;

fn open_redirect(path: &[u8], write: bool, append: bool) -> i32 {
    let path = cstr(path);
    let flags = if write {
        O_WRONLY | O_CREAT | if append { O_APPEND } else { O_TRUNC }
    } else {
        O_RDONLY
    };
    let fd = sys::open(path.as_ptr(), flags, 0o644);
    if fd < 0 { -1 } else { fd as i32 }
}

fn spawn_stage(
    stage: &Stage,
    stdin_fd: i32,
    stdout_fd: i32,
    pipes: &[[i32; 2]],
    group: Option<isize>,
    is_background: bool,
    env: &ShellEnv,
) -> isize {
    let pid = sys::fork();
    let has_own_group = has_job_control();
    // Both do this, because either may be the first to run.
    if pid != 0 {
        if pid > 0 && has_own_group {
            let _ = sys::setpgid(pid as usize, group.unwrap_or(pid) as usize);
        }
        return pid;
    }
    if has_own_group {
        let _ = sys::setpgid(0, group.unwrap_or(0) as usize);
        if !is_background {
            // Before the program can read, which would stop it in the background.
            set_tty_foreground(sys::getpgrp());
        }
        end_job_control();
    } else if is_background {
        // The keys are not for it.
        set_actions(&KEY_SIGNALS, IGNORE);
        let nothing = sys::open(b"/dev/null\0".as_ptr(), O_RDONLY, 0);
        if nothing > 0 {
            sys::dup2(nothing as i32, FD_STDIN);
            sys::close(nothing as i32);
        }
    }

    if stdin_fd != FD_STDIN {
        sys::dup2(stdin_fd, FD_STDIN);
        sys::close(stdin_fd);
    }
    if stdout_fd != FD_STDOUT {
        sys::dup2(stdout_fd, FD_STDOUT);
        sys::close(stdout_fd);
    }
    for fds in pipes {
        sys::close(fds[0]);
        sys::close(fds[1]);
    }

    if apply_redirections(stage, None).is_err() {
        sys::exit(1);
    }

    let prog = &stage.argv[0];
    let path_c = if prog.contains(&b'/') {
        cstr(prog)
    } else if let Some(path) = external_command_path_with_assignments(prog, env, &stage.assignments)
    {
        cstr(&path)
    } else {
        cstr(prog)
    };

    let mut owned_args: Vec<Vec<u8>> = Vec::with_capacity(stage.argv.len());
    for a in &stage.argv {
        owned_args.push(cstr(a));
    }
    let mut argv_ptrs: Vec<*const u8> = owned_args.iter().map(|v| v.as_ptr()).collect();
    argv_ptrs.push(ptr::null());
    let owned_env = env.entries_with_assignments(&stage.assignments);
    let mut env_ptrs: Vec<*const u8> = owned_env.iter().map(|v| v.as_ptr()).collect();
    env_ptrs.push(ptr::null());

    let _ = sys::execve(path_c.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
    let _ = sys::write(FD_STDERR, b"sh: exec failed: ");
    let _ = sys::write(FD_STDERR, prog);
    let _ = sys::write(FD_STDERR, b"\n");
    sys::exit(127);
}

fn run_pipeline(
    line: &[u8],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: i32,
) -> i32 {
    let segments = split_pipeline(line);

    let stages: Vec<(Stage, bool)> = segments
        .iter()
        .map(|s| parse_stage(s, env, last_status))
        .collect();
    let background = stages.last().map(|(_, bg)| *bg).unwrap_or(false);

    if stages.len() == 1 {
        let (stage, _) = &stages[0];
        if stage.argv.is_empty() {
            for assignment in &stage.assignments {
                env.set(&assignment.name, &assignment.value);
            }
            return 0;
        }
        let assignment_backups = env.apply_assignments(&stage.assignments);
        if let Some(rc) = run_function(
            &stage.argv[0],
            &stage.argv[1..],
            jobs,
            next_job_id,
            env,
            last_status,
        ) {
            env.restore_assignments(assignment_backups);
            return rc;
        }
        if let Some(rc) = builtin(stage, jobs, next_job_id, env, last_status) {
            env.restore_assignments(assignment_backups);
            return rc;
        }
        env.restore_assignments(assignment_backups);
    }

    let n = stages.len();
    let mut pipes: Vec<[i32; 2]> = Vec::with_capacity(n.saturating_sub(1));
    for _ in 0..n.saturating_sub(1) {
        let mut fds: [i32; 2] = [0, 0];
        let r = sys::pipe(fds.as_mut_ptr());
        if r < 0 {
            let _ = sys::write(FD_STDERR, b"sh: pipe failed\n");
            return 1;
        }
        pipes.push(fds);
    }

    let mut pids: Vec<isize> = Vec::with_capacity(n);
    for (i, (stage, _bg)) in stages.iter().enumerate() {
        if stage.argv.is_empty() {
            continue;
        }
        let stdin_fd = if i == 0 { FD_STDIN } else { pipes[i - 1][0] };
        let stdout_fd = if i + 1 == n { FD_STDOUT } else { pipes[i][1] };
        let pid = spawn_stage(
            stage,
            stdin_fd,
            stdout_fd,
            &pipes,
            pids.first().copied(),
            background,
            env,
        );
        if pid < 0 {
            let _ = sys::write(FD_STDERR, b"sh: fork failed\n");
            return 1;
        }
        pids.push(pid);
    }

    for fds in &pipes {
        sys::close(fds[0]);
        sys::close(fds[1]);
    }

    let Some(first) = pids.first().copied() else {
        return 0;
    };
    let group = if has_job_control() {
        first
    } else {
        sys::getpgrp()
    };
    let job = Job {
        id: *next_job_id,
        group,
        pids,
        status: 0,
        command: line.to_vec(),
        state: JobState::Running,
    };
    let known_jobs = jobs.len();
    let status = if background {
        print_job(&job);
        jobs.push(job);
        0
    } else {
        run_in_foreground(job, jobs)
    };
    if jobs.len() > known_jobs {
        *next_job_id += 1;
    }
    status
}

fn run_line(
    line: &[u8],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: i32,
) -> i32 {
    let cleaned: Vec<u8> = line.iter().copied().filter(|b| *b != b'\r').collect();
    let commands = split_command_list(&cleaned);
    if commands.is_empty() {
        return 0;
    }

    let mut status = last_status;
    for command in commands {
        match command.op {
            ListOp::Always => {}
            ListOp::And if status != 0 => continue,
            ListOp::Or if status == 0 => continue,
            ListOp::And | ListOp::Or => {}
        }
        status = run_pipeline(trim_ascii(&command.bytes), jobs, next_job_id, env, status);
    }
    status
}

fn is_if_start(line: &[u8]) -> bool {
    line == b"if"
        || line
            .strip_prefix(b"if")
            .is_some_and(|rest| rest.first().is_some_and(|byte| byte.is_ascii_whitespace()))
}

fn is_for_start(line: &[u8]) -> bool {
    line == b"for"
        || line
            .strip_prefix(b"for")
            .is_some_and(|rest| rest.first().is_some_and(|byte| byte.is_ascii_whitespace()))
}

fn is_while_start(line: &[u8]) -> bool {
    line == b"while"
        || line
            .strip_prefix(b"while")
            .is_some_and(|rest| rest.first().is_some_and(|byte| byte.is_ascii_whitespace()))
}

fn is_case_start(line: &[u8]) -> bool {
    line == b"case"
        || line
            .strip_prefix(b"case")
            .is_some_and(|rest| rest.first().is_some_and(|byte| byte.is_ascii_whitespace()))
}

fn is_control_command(line: &[u8], keyword: &[u8]) -> bool {
    line == keyword
        || line
            .strip_prefix(keyword)
            .is_some_and(|rest| rest.first().is_some_and(|byte| byte.is_ascii_whitespace()))
}

fn parse_function_header(line: &[u8]) -> Option<(Vec<u8>, bool)> {
    let line = trim_ascii(line);
    if let Some(paren) = line.windows(2).position(|bytes| bytes == b"()") {
        let name = trim_ascii(&line[..paren]);
        if !valid_name(name) {
            return None;
        }
        let rest = trim_ascii(&line[paren + 2..]);
        return if rest.is_empty() {
            Some((name.to_vec(), false))
        } else if rest == b"{" {
            Some((name.to_vec(), true))
        } else {
            None
        };
    }

    let rest = line.strip_prefix(b"function")?;
    if !rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let rest = trim_ascii(rest);
    let name_end = rest
        .iter()
        .position(|byte| byte.is_ascii_whitespace() || *byte == b'{')
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if !valid_name(name) {
        return None;
    }
    let rest = trim_ascii(&rest[name_end..]);
    if rest.is_empty() {
        Some((name.to_vec(), false))
    } else if rest == b"{" {
        Some((name.to_vec(), true))
    } else {
        None
    }
}

fn strip_trailing_then(mut line: &[u8]) -> (&[u8], bool) {
    line = trim_ascii(line);
    if line.len() < 4 || &line[line.len() - 4..] != b"then" {
        return (line, false);
    }
    let before_then = &line[..line.len() - 4];
    if before_then
        .last()
        .is_none_or(|byte| !byte.is_ascii_whitespace())
    {
        return (line, false);
    }
    let mut condition = trim_ascii(before_then);
    if condition.ends_with(b";") {
        condition = trim_ascii(&condition[..condition.len() - 1]);
    }
    (condition, true)
}

fn strip_trailing_do(mut line: &[u8]) -> (&[u8], bool) {
    line = trim_ascii(line);
    if line.len() < 2 || &line[line.len() - 2..] != b"do" {
        return (line, false);
    }
    let before_do = &line[..line.len() - 2];
    if before_do
        .last()
        .is_none_or(|byte| !byte.is_ascii_whitespace())
    {
        return (line, false);
    }
    let mut words = trim_ascii(before_do);
    if words.ends_with(b";") {
        words = trim_ascii(&words[..words.len() - 1]);
    }
    (words, true)
}

fn strip_trailing_in(mut line: &[u8]) -> (&[u8], bool) {
    line = trim_ascii(line);
    if line.len() < 2 || &line[line.len() - 2..] != b"in" {
        return (line, false);
    }
    let before_in = &line[..line.len() - 2];
    if before_in
        .last()
        .is_none_or(|byte| !byte.is_ascii_whitespace())
    {
        return (line, false);
    }
    (trim_ascii(before_in), true)
}

fn parse_if_condition(line: &[u8]) -> Option<(Vec<u8>, bool)> {
    let rest = line.strip_prefix(b"if")?;
    if !rest.is_empty() && !rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let (condition, has_then) = strip_trailing_then(rest);
    if condition.is_empty() {
        None
    } else {
        Some((condition.to_vec(), has_then))
    }
}

fn parse_for_clause(
    line: &[u8],
    env: &ShellEnv,
    last_status: i32,
) -> Option<(Vec<u8>, Vec<Vec<u8>>, bool)> {
    let rest = trim_ascii(line.strip_prefix(b"for")?);
    let name_end = rest.iter().position(|byte| byte.is_ascii_whitespace())?;
    let name = &rest[..name_end];
    if !valid_name(name) {
        return None;
    }
    let rest = trim_ascii(&rest[name_end..]);
    let after_in = if rest == b"in" {
        &[][..]
    } else if rest.starts_with(b"in") && rest.get(2).is_some_and(|byte| byte.is_ascii_whitespace())
    {
        trim_ascii(&rest[2..])
    } else {
        return None;
    };
    let (words_part, inline_do) = strip_trailing_do(after_in);
    let mut words = Vec::new();
    for token in lex_segment(words_part, env, last_status) {
        for expanded in expand_argv_token(token, env) {
            words.push(expanded);
        }
    }
    Some((name.to_vec(), words, inline_do))
}

fn parse_while_condition(line: &[u8]) -> Option<(Vec<u8>, bool)> {
    let rest = line.strip_prefix(b"while")?;
    if !rest.is_empty() && !rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let (condition, has_do) = strip_trailing_do(rest);
    if condition.is_empty() {
        None
    } else {
        Some((condition.to_vec(), has_do))
    }
}

fn parse_case_word(line: &[u8], env: &ShellEnv, last_status: i32) -> Option<Vec<u8>> {
    let rest = line.strip_prefix(b"case")?;
    if !rest.is_empty() && !rest.first().is_some_and(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let (word_part, has_in) = strip_trailing_in(rest);
    if !has_in || word_part.is_empty() {
        return None;
    }
    for token in lex_segment(word_part, env, last_status) {
        if let Some(word) = expand_argv_token(token, env).into_iter().next() {
            return Some(word);
        }
    }
    None
}

fn find_if_bounds(lines: &[Vec<u8>], body_start: usize) -> Option<(Option<usize>, usize)> {
    let mut depth = 0usize;
    let mut else_index = None;
    let mut index = body_start;
    while index < lines.len() {
        let line = trim_ascii(&lines[index]);
        if is_if_start(line) {
            depth += 1;
        } else if line == b"fi" {
            if depth == 0 {
                return Some((else_index, index));
            }
            depth -= 1;
        } else if line == b"else" && depth == 0 && else_index.is_none() {
            else_index = Some(index);
        }
        index += 1;
    }
    None
}

fn find_loop_done(lines: &[Vec<u8>], body_start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = body_start;
    while index < lines.len() {
        let line = trim_ascii(&lines[index]);
        if is_for_start(line) || is_while_start(line) {
            depth += 1;
        } else if line == b"done" {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
        }
        index += 1;
    }
    None
}

fn find_case_esac(lines: &[Vec<u8>], body_start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = body_start;
    while index < lines.len() {
        let line = trim_ascii(&lines[index]);
        if is_case_start(line) {
            depth += 1;
        } else if line == b"esac" {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
        }
        index += 1;
    }
    None
}

fn find_function_end(lines: &[Vec<u8>], body_start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut index = body_start;
    while index < lines.len() {
        let line = trim_ascii(&lines[index]);
        if parse_function_header(line).is_some() {
            depth += 1;
        } else if line == b"}" {
            if depth == 0 {
                return Some(index);
            }
            depth -= 1;
        }
        index += 1;
    }
    None
}

fn find_case_arm_end(lines: &[Vec<u8>], arm_start: usize, case_end: usize) -> usize {
    let mut depth = 0usize;
    let mut index = arm_start;
    while index < case_end {
        let line = trim_ascii(&lines[index]);
        if is_case_start(line) {
            depth += 1;
        } else if line == b"esac" && depth > 0 {
            depth -= 1;
        } else if line == b";;" && depth == 0 {
            return index;
        }
        index += 1;
    }
    case_end
}

fn is_case_arm_header(line: &[u8]) -> bool {
    trim_ascii(line).ends_with(b")")
}

fn case_pattern_match(pattern: &[u8], word: &[u8]) -> bool {
    let mut p = 0usize;
    let mut w = 0usize;
    let mut star: Option<usize> = None;
    let mut retry = 0usize;
    while w < word.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == word[w]) {
            p += 1;
            w += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = w;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            retry += 1;
            w = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn case_arm_matches(header: &[u8], word: &[u8]) -> bool {
    let mut patterns = trim_ascii(header);
    if !patterns.ends_with(b")") {
        return false;
    }
    patterns = trim_ascii(&patterns[..patterns.len() - 1]);
    if patterns.starts_with(b"(") {
        patterns = trim_ascii(&patterns[1..]);
    }
    for pattern in patterns.split(|byte| *byte == b'|') {
        if case_pattern_match(trim_ascii(pattern), word) {
            return true;
        }
    }
    false
}

fn execute_script_lines(
    lines: &[Vec<u8>],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: &mut i32,
) -> bool {
    let mut index = 0usize;
    while index < lines.len() {
        let line = trim_ascii(&lines[index]);
        if let Some((name, inline_brace)) = parse_function_header(line) {
            let mut body_start = index + 1;
            if !inline_brace {
                if body_start >= lines.len() || trim_ascii(&lines[body_start]) != b"{" {
                    let _ = sys::write(FD_STDERR, b"sh: expected function body\n");
                    *last_status = 2;
                    return false;
                }
                body_start += 1;
            }
            let Some(end_index) = find_function_end(lines, body_start) else {
                let _ = sys::write(FD_STDERR, b"sh: expected }\n");
                *last_status = 2;
                return false;
            };
            env.set_function(&name, &lines[body_start..end_index]);
            *last_status = 0;
            index = end_index + 1;
            continue;
        }

        if is_if_start(line) {
            let Some((condition, inline_then)) = parse_if_condition(line) else {
                let _ = sys::write(FD_STDERR, b"sh: syntax error in if\n");
                *last_status = 2;
                return false;
            };
            let mut body_start = index + 1;
            if !inline_then {
                if body_start >= lines.len() || trim_ascii(&lines[body_start]) != b"then" {
                    let _ = sys::write(FD_STDERR, b"sh: expected then\n");
                    *last_status = 2;
                    return false;
                }
                body_start += 1;
            }
            let Some((else_index, fi_index)) = find_if_bounds(lines, body_start) else {
                let _ = sys::write(FD_STDERR, b"sh: expected fi\n");
                *last_status = 2;
                return false;
            };

            let condition_status = run_line(&condition, jobs, next_job_id, env, *last_status);
            if condition_status == 0 {
                let end = else_index.unwrap_or(fi_index);
                if body_start < end {
                    if !execute_script_lines(
                        &lines[body_start..end],
                        jobs,
                        next_job_id,
                        env,
                        last_status,
                    ) {
                        return false;
                    }
                    if env.loop_signal.is_some() || env.return_status.is_some() {
                        return true;
                    }
                } else {
                    *last_status = 0;
                }
            } else if let Some(else_index) = else_index {
                if else_index + 1 < fi_index {
                    if !execute_script_lines(
                        &lines[else_index + 1..fi_index],
                        jobs,
                        next_job_id,
                        env,
                        last_status,
                    ) {
                        return false;
                    }
                    if env.loop_signal.is_some() || env.return_status.is_some() {
                        return true;
                    }
                } else {
                    *last_status = 0;
                }
            } else {
                *last_status = 0;
            }
            index = fi_index + 1;
            continue;
        }

        if is_for_start(line) {
            let Some((name, words, inline_do)) = parse_for_clause(line, env, *last_status) else {
                let _ = sys::write(FD_STDERR, b"sh: syntax error in for\n");
                *last_status = 2;
                return false;
            };
            let mut body_start = index + 1;
            if !inline_do {
                if body_start >= lines.len() || trim_ascii(&lines[body_start]) != b"do" {
                    let _ = sys::write(FD_STDERR, b"sh: expected do\n");
                    *last_status = 2;
                    return false;
                }
                body_start += 1;
            }
            let Some(done_index) = find_loop_done(lines, body_start) else {
                let _ = sys::write(FD_STDERR, b"sh: expected done\n");
                *last_status = 2;
                return false;
            };
            if words.is_empty() {
                *last_status = 0;
            }
            for word in words {
                env.set(&name, &word);
                if !execute_script_lines(
                    &lines[body_start..done_index],
                    jobs,
                    next_job_id,
                    env,
                    last_status,
                ) {
                    return false;
                }
                if env.return_status.is_some() {
                    return true;
                }
                match env.loop_signal {
                    Some(LoopSignal::Break) => {
                        env.loop_signal = None;
                        break;
                    }
                    Some(LoopSignal::Continue) => {
                        env.loop_signal = None;
                        continue;
                    }
                    None => {}
                }
            }
            index = done_index + 1;
            continue;
        }

        if is_while_start(line) {
            let Some((condition, inline_do)) = parse_while_condition(line) else {
                let _ = sys::write(FD_STDERR, b"sh: syntax error in while\n");
                *last_status = 2;
                return false;
            };
            let mut body_start = index + 1;
            if !inline_do {
                if body_start >= lines.len() || trim_ascii(&lines[body_start]) != b"do" {
                    let _ = sys::write(FD_STDERR, b"sh: expected do\n");
                    *last_status = 2;
                    return false;
                }
                body_start += 1;
            }
            let Some(done_index) = find_loop_done(lines, body_start) else {
                let _ = sys::write(FD_STDERR, b"sh: expected done\n");
                *last_status = 2;
                return false;
            };
            let mut ran = false;
            while run_line(&condition, jobs, next_job_id, env, *last_status) == 0 {
                ran = true;
                if !execute_script_lines(
                    &lines[body_start..done_index],
                    jobs,
                    next_job_id,
                    env,
                    last_status,
                ) {
                    return false;
                }
                if env.return_status.is_some() {
                    return true;
                }
                match env.loop_signal {
                    Some(LoopSignal::Break) => {
                        env.loop_signal = None;
                        break;
                    }
                    Some(LoopSignal::Continue) => {
                        env.loop_signal = None;
                        continue;
                    }
                    None => {}
                }
            }
            if !ran {
                *last_status = 0;
            }
            index = done_index + 1;
            continue;
        }

        if is_case_start(line) {
            let Some(word) = parse_case_word(line, env, *last_status) else {
                let _ = sys::write(FD_STDERR, b"sh: syntax error in case\n");
                *last_status = 2;
                return false;
            };
            let body_start = index + 1;
            let Some(esac_index) = find_case_esac(lines, body_start) else {
                let _ = sys::write(FD_STDERR, b"sh: expected esac\n");
                *last_status = 2;
                return false;
            };
            let mut arm = body_start;
            let mut matched = false;
            while arm < esac_index {
                let arm_header = trim_ascii(&lines[arm]);
                if arm_header == b";;" {
                    arm += 1;
                    continue;
                }
                if !is_case_arm_header(arm_header) {
                    let _ = sys::write(FD_STDERR, b"sh: expected case pattern\n");
                    *last_status = 2;
                    return false;
                }
                let arm_body = arm + 1;
                let arm_end = find_case_arm_end(lines, arm_body, esac_index);
                if !matched && case_arm_matches(arm_header, &word) {
                    matched = true;
                    if arm_body < arm_end {
                        if !execute_script_lines(
                            &lines[arm_body..arm_end],
                            jobs,
                            next_job_id,
                            env,
                            last_status,
                        ) {
                            return false;
                        }
                        if env.loop_signal.is_some() || env.return_status.is_some() {
                            return true;
                        }
                    } else {
                        *last_status = 0;
                    }
                }
                arm = if arm_end < esac_index {
                    arm_end + 1
                } else {
                    arm_end
                };
            }
            if !matched {
                *last_status = 0;
            }
            index = esac_index + 1;
            continue;
        }

        if is_control_command(line, b"break") {
            env.loop_signal = Some(LoopSignal::Break);
            return true;
        }

        if is_control_command(line, b"continue") {
            env.loop_signal = Some(LoopSignal::Continue);
            return true;
        }

        if line == b"then"
            || line == b"else"
            || line == b"fi"
            || line == b"do"
            || line == b"done"
            || line == b";;"
            || line == b"esac"
            || line == b"{"
            || line == b"}"
        {
            let _ = sys::write(FD_STDERR, b"sh: unexpected control word\n");
            *last_status = 2;
            return false;
        }
        *last_status = run_line(line, jobs, next_job_id, env, *last_status);
        if env.loop_signal.is_some() || env.return_status.is_some() {
            return true;
        }
        index += 1;
    }
    true
}

fn run_script_file(
    path: &[u8],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: &mut i32,
) -> bool {
    let Some(data) = read_file(path) else {
        return false;
    };
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for raw in data.split(|byte| *byte == b'\n') {
        let line = raw
            .iter()
            .copied()
            .take_while(|byte| *byte != b'\r')
            .collect::<Vec<u8>>();
        let trimmed = line
            .iter()
            .position(|byte| *byte != b' ' && *byte != b'\t')
            .map(|start| &line[start..])
            .unwrap_or(&[]);
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        lines.push(trimmed.to_vec());
    }
    if !execute_script_lines(&lines, jobs, next_job_id, env, last_status) {
        return false;
    }
    if let Some(return_status) = env.return_status.take() {
        *last_status = return_status;
        return true;
    }
    match env.loop_signal.take() {
        Some(LoopSignal::Break) => {
            let _ = sys::write(FD_STDERR, b"sh: break outside loop\n");
            *last_status = 2;
            false
        }
        Some(LoopSignal::Continue) => {
            let _ = sys::write(FD_STDERR, b"sh: continue outside loop\n");
            *last_status = 2;
            false
        }
        None => true,
    }
}

fn run_profile(
    path: &[u8],
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: &mut i32,
) {
    let _ = run_script_file(path, jobs, next_job_id, env, last_status);
}

fn enter_login_home(env: &ShellEnv) {
    if let Some(home) = env.get(b"HOME") {
        let path = cstr(home);
        let _ = sys::chdir(path.as_ptr());
    }
}

fn run_login_profiles(
    jobs: &mut Vec<Job>,
    next_job_id: &mut usize,
    env: &mut ShellEnv,
    last_status: &mut i32,
) {
    run_profile(b"/etc/profile", jobs, next_job_id, env, last_status);
    if let Some(home) = env.get(b"HOME") {
        let mut profile = Vec::with_capacity(home.len() + b"/.profile".len());
        profile.extend_from_slice(home);
        profile.extend_from_slice(b"/.profile");
        run_profile(&profile, jobs, next_job_id, env, last_status);
    }
}

fn main(args: &[&[u8]], inherited_env: &[Vec<u8>]) -> i32 {
    let mut jobs: Vec<Job> = Vec::new();
    let mut next_job_id = 1usize;
    let mut history: Vec<Vec<u8>> = Vec::new();
    let mut env = ShellEnv::from_envp(inherited_env);
    let default_arg0 = args.first().copied().unwrap_or(b"sh");
    env.set_positionals(default_arg0, &[]);
    let mut last_status = 0;
    let login_shell = args
        .first()
        .map(|arg| arg.starts_with(b"-") || *arg == b"-l")
        .unwrap_or(false)
        || args.iter().any(|arg| *arg == b"--login");
    if login_shell {
        enter_login_home(&env);
        run_login_profiles(&mut jobs, &mut next_job_id, &mut env, &mut last_status);
    }
    let mut script: Option<&[u8]> = None;
    let mut index = 1usize;
    while index < args.len() {
        let arg = args[index];
        if arg == b"--login" || arg == b"-l" {
            index += 1;
            continue;
        }
        if arg == b"-c" {
            let Some(command) = args.get(index + 1) else {
                let _ = sys::write(FD_STDERR, b"sh: -c requires an argument\n");
                return 2;
            };
            let arg0 = args.get(index + 2).copied().unwrap_or(b"sh");
            let rest = if index + 3 < args.len() {
                &args[index + 3..]
            } else {
                &[]
            };
            env.set_positionals(arg0, rest);
            return run_line(command, &mut jobs, &mut next_job_id, &mut env, last_status);
        }
        script = Some(arg);
        env.set_positionals(arg, &args[index + 1..]);
        break;
    }
    if let Some(script) = script {
        if !run_script_file(
            script,
            &mut jobs,
            &mut next_job_id,
            &mut env,
            &mut last_status,
        ) {
            let _ = sys::write(FD_STDERR, b"sh: cannot open script\n");
            return 127;
        }
        return last_status;
    }
    start_job_control();
    loop {
        report_ended_jobs(&mut jobs);
        let prompt = env.get(b"PS1").unwrap_or(PS1).to_vec();
        match read_interactive_line(&prompt, &mut env, &history) {
            Some((line, raw_mode)) => {
                if raw_mode {
                    log_interactive_line(&line);
                }
                if line.is_empty() {
                    continue;
                }
                if history
                    .last()
                    .is_none_or(|previous| previous.as_slice() != line.as_slice())
                {
                    history.push(line.clone());
                    if history.len() > HISTORY_LIMIT {
                        history.remove(0);
                    }
                }
                last_status = run_line(&line, &mut jobs, &mut next_job_id, &mut env, last_status);
                if env.return_status.take().is_some() {
                    let _ = sys::write(FD_STDERR, b"sh: return outside function\n");
                    last_status = 2;
                }
            }
            None => {
                let _ = sys::write(FD_STDOUT, b"\n");
                return 0;
            }
        }
        let _ = String::new();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _start(argc: i64, argv: *const *const u8, envp: *const *const u8) -> ! {
    let argc = if argc < 0 { 0 } else { argc as usize };
    let args = ristux_userland::argv_slice(argc, argv);
    let arg_refs: Vec<&[u8]> = args.iter().map(|arg| *arg).collect();
    let inherited_env: Vec<Vec<u8>> = ristux_userland::envp_slice(envp)
        .into_iter()
        .map(Vec::from)
        .collect();
    let status = main(&arg_refs, &inherited_env);
    sys::exit(status);
}
