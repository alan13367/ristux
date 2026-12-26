//! Turns the file of a program into memory that is ready to run.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::{arch::x86_64::__cpuid, ops::Range};

use super::{Memory, Unusable, limits::Limits};
use crate::{
    boot_config, entropy,
    fs::{self, At, MappedFile, VfsError},
    memory::{
        address_space::{AddressSpace, Backing, MMAP_START, UserAccess, UserProtection},
        frame_allocator::FRAME_SIZE,
        paging::{self, PagingError},
    },
    security::{self, Credentials},
    userspace::elf::{self, InvalidElf, Segment},
};

/// Most memory that the arguments and the environment of a program can take, as
/// on Linux: a part of the stack.
pub const MAX_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
const SYSCALL_TRAMPOLINE_BASE: usize = 0x4000_0000;
const SYSCALL_TRAMPOLINE_STRIDE: usize = 0x20;
/// Where FS points when a program starts: to zeros after the stubs. A library that keeps
/// the address of its data at the start of that data sees so that there is none yet.
pub const NO_THREAD_DATA: usize = SYSCALL_TRAMPOLINE_BASE + FRAME_SIZE / 2;
/// Code that compilers without an assembler cannot make themselves.
const SYSCALL_TRAMPOLINE_STUBS: [&[u8]; 10] = [
    // extern "C" fn(nr) -> isize
    &[0x48, 0x89, 0xf8, 0x0f, 0x05, 0xc3],
    // extern "C" fn(nr, a0) -> isize
    &[0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x0f, 0x05, 0xc3],
    // extern "C" fn(nr, a0, a1) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3, a4) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x4d, 0x89, 0xc8, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn(nr, a0, a1, a2, a3, a4, a5) -> isize
    &[
        0x48, 0x89, 0xf8, 0x48, 0x89, 0xf7, 0x48, 0x89, 0xd6, 0x48, 0x89, 0xca, 0x4d, 0x89, 0xc2,
        0x4d, 0x89, 0xc8, 0x4c, 0x8b, 0x4c, 0x24, 0x08, 0x0f, 0x05, 0xc3,
    ],
    // extern "C" fn() -> usize: mov rax, fs:[0]
    &[0x64, 0x48, 0x8b, 0x04, 0x25, 0, 0, 0, 0, 0xc3],
    // extern "C" fn(addr, len) -> !: munmap and exit(0), without using the stack
    &[
        0xb8, 11, 0, 0, 0, 0x0f, 0x05, 0x31, 0xff, 0xb8, 60, 0, 0, 0, 0x0f, 0x05, 0x0f, 0x0b,
    ],
    // What a signal handler returns to: rt_sigreturn
    &[0xb8, 15, 0, 0, 0, 0x0f, 0x05, 0x0f, 0x0b],
];
/// Ends a signal handler, unless the program has its own code for that.
pub const SIGNAL_RESTORER: usize = SYSCALL_TRAMPOLINE_BASE + 9 * SYSCALL_TRAMPOLINE_STRIDE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecError {
    File(VfsError),
    InvalidImage,
    TooManyArguments,
    OutOfMemory,
}

impl From<Unusable> for ExecError {
    fn from(err: Unusable) -> Self {
        match err {
            Unusable::OutOfMemory => Self::OutOfMemory,
            Unusable::Forbidden => Self::InvalidImage,
            Unusable::NoContents => Self::File(VfsError::Io),
        }
    }
}

impl From<PagingError> for ExecError {
    fn from(err: PagingError) -> Self {
        Unusable::from(err).into()
    }
}

impl From<InvalidElf> for ExecError {
    fn from(_: InvalidElf) -> Self {
        Self::InvalidImage
    }
}

impl From<VfsError> for ExecError {
    fn from(err: VfsError) -> Self {
        Self::File(err)
    }
}

/// Where programs go that can be anywhere. There is a lot of room for the heap behind them.
const MOVABLE_PROGRAM: usize = 0x0800_0000_0000;
/// Programs for Ristux are never below this address, and those for Linux usually are.
const FIRST_OWN_ADDRESS: usize = 0x4000_0000;
/// The longest path of a program that loads others.
const MAX_INTERPRETER_LEN: usize = 4096;

/// What the registers of the program must contain at its start.
#[derive(Clone, Copy)]
pub struct Start {
    pub entry: u64,
    /// It finds everything on the stack, and not in registers.
    pub is_for_linux: bool,
    pub stack_top: usize,
    pub argc: usize,
    pub argv_ptr: usize,
    pub envp_ptr: usize,
}

struct StackSetup {
    top: usize,
    argv_ptr: usize,
    envp_ptr: usize,
}

/// What a program can learn about itself from the end of its stack.
struct Facts {
    table: usize,
    entry_len: usize,
    entry_count: usize,
    interpreter_base: usize,
    entry: usize,
    clock: usize,
}

/// What `/proc` says about the program that a process runs.
#[derive(Clone)]
pub struct Program {
    pub path: Arc<str>,
    /// Each with a zero at the end.
    pub arguments: Arc<[u8]>,
    pub environment: Arc<[u8]>,
}

/// The last part of a path, as short as the name of a process can be.
fn short_name(path: &str) -> String {
    const MOST: usize = 15;
    let name = path.rsplit('/').next().unwrap_or(path);
    let end = (0..=MOST.min(name.len()))
        .rev()
        .find(|end| name.is_char_boundary(*end));
    String::from(&name[..end.unwrap_or(0)])
}

fn joined(texts: &[Vec<u8>]) -> Arc<[u8]> {
    /// Only a part of very many arguments is kept.
    const MOST: usize = 128 * 1024;
    let mut all = Vec::new();
    for text in texts {
        let left = MOST - all.len();
        if text.len() >= left {
            break;
        }
        all.extend_from_slice(text);
        all.push(0);
    }
    all.into()
}

/// A program that is ready to run.
pub struct Image {
    pub name: String,
    pub program: Program,
    pub memory: Arc<Memory>,
    pub start: Start,
    pub credentials: Credentials,
    /// Others of the same user may not look into it.
    pub is_private: bool,
}

/// Loads a program with the rights of a user, which setuid and setgid can change.
pub fn load(
    program: At,
    name: &str,
    mut args: Vec<Vec<u8>>,
    env: &[Vec<u8>],
    mut credentials: Credentials,
    limits: &Limits,
) -> Result<Image, ExecError> {
    // Scripts name the program that runs them, which can be a script again.
    let mut path = String::from(program.path);
    let mut known_as = String::from(name);
    let mut depth = 0;
    let mut start = [0; SCRIPT_LINE_MAX];
    let (metadata, file) = loop {
        let at = At {
            path: &path,
            ..program
        };
        let (metadata, file) = fs::open_program(at, credentials)?;
        let len = file.read_at(0, &mut start)?;
        let Some((interpreter, script_args)) = parse_shebang(&known_as, &start[..len], &args)?
        else {
            break (metadata, file);
        };
        depth += 1;
        if depth > MAX_SHEBANG_DEPTH {
            return Err(VfsError::TooManySymlinks.into());
        }
        known_as.clone_from(&interpreter);
        path = interpreter;
        args = script_args;
    };
    // In a sandbox nobody gets more rights.
    // Nor does a program into which a user can look.
    let is_free =
        credentials.sandbox.is_none() && !credentials.keeps_rights && !super::is_watched_by_user();
    // A copy of the program in memory would show what the user may not read.
    let mut is_private = !metadata.can_access(credentials, security::Access::Read);
    if is_free && metadata.mode.0 & security::SETUID != 0 {
        is_private |= credentials.euid != metadata.owner;
        credentials.euid = metadata.owner;
    }
    if is_free && metadata.mode.0 & security::SETGID != 0 {
        is_private |= credentials.egid != metadata.group;
        credentials.egid = metadata.group;
    }
    credentials.suid = credentials.euid;
    credentials.sgid = credentials.egid;

    let memory = Memory::new(AddressSpace::new().map_err(|_| ExecError::OutOfMemory)?);
    memory.change(|space| {
        space.limits = limits.memory();
        // As on Linux, one can turn this off for looking for errors.
        if !boot_config::contains("norandmaps") {
            space.randomize();
        }
    });
    memory.belong_to(&credentials);
    if let Some(sandbox) = credentials.sandbox {
        memory.join(sandbox.place());
    }
    let start = fill(
        &memory,
        &file,
        &Given {
            place: At {
                path: &path,
                ..program
            },
            args: &args,
            env,
            credentials,
            stack_len: limits.stack_len(),
        },
    )?;
    Ok(Image {
        // A script has its own name, and not that of the program that runs it.
        name: short_name(name),
        program: Program {
            path: file.path().unwrap_or(path).into(),
            arguments: joined(&args),
            environment: joined(env),
        },
        is_private,
        memory,
        start,
        credentials,
    })
}

/// What a program gets from the one that starts it.
struct Given<'a> {
    /// The file that is loaded, which is not the script that names it.
    place: At<'a>,
    /// Usually text, but a program can put any bytes there, except zeros.
    args: &'a [Vec<u8>],
    env: &'a [Vec<u8>],
    credentials: Credentials,
    stack_len: usize,
}

/// The headers of a file, and what follows from them.
struct Headers {
    header: elf::Header,
    table: Vec<u8>,
}

impl Headers {
    fn read(file: &MappedFile) -> Result<Self, ExecError> {
        let mut start = [0; elf::HEADER_LEN];
        read_exactly(file, 0, &mut start)?;
        let header = elf::Header::parse(&start)?;
        let mut table = Vec::new();
        table
            .try_reserve_exact(header.table_len)
            .map_err(|_| ExecError::OutOfMemory)?;
        table.resize(header.table_len, 0);
        read_exactly(file, header.table_offset, &mut table)?;
        Ok(Self { header, table })
    }

    /// The first address, and the one after the last.
    fn range(&self) -> Result<Range<usize>, ExecError> {
        let mut range = usize::MAX..0;
        for segment in self.header.segments(&self.table) {
            let segment = segment?;
            range.start = range.start.min(segment.addr);
            range.end = range.end.max(segment.addr + segment.mem_len);
        }
        if range.is_empty() {
            return Err(ExecError::InvalidImage);
        }
        Ok(range)
    }

    /// The program that has to load this one, if it uses libraries.
    fn interpreter(&self, file: &MappedFile) -> Result<Option<String>, ExecError> {
        let Some((offset, len)) = self.header.interpreter(&self.table) else {
            return Ok(None);
        };
        if len > MAX_INTERPRETER_LEN {
            return Err(ExecError::InvalidImage);
        }
        let mut path = Vec::new();
        path.try_reserve_exact(len)
            .map_err(|_| ExecError::OutOfMemory)?;
        path.resize(len, 0);
        read_exactly(file, offset, &mut path)?;
        let path = path.strip_suffix(&[0]).ok_or(ExecError::InvalidImage)?;
        let path = core::str::from_utf8(path).map_err(|_| ExecError::InvalidImage)?;
        try_exec_string(path).map(Some)
    }

    /// Loads all segments, `base` further up than they say and not after `most`. Returns where
    /// they end, and where the table of segments is.
    fn load(
        &self,
        memory: &Memory,
        file: &Arc<MappedFile>,
        base: usize,
        most: usize,
    ) -> Result<(usize, usize), ExecError> {
        let file_size = file.size()?;
        let (mut end, mut table) = (0, 0);
        for segment in self.header.segments(&self.table) {
            let segment = segment?.moved(base)?;
            // Otherwise the program would fail later, when it uses what is missing.
            if (segment.file_offset + segment.file_len) as u64 > file_size {
                return Err(ExecError::InvalidImage);
            }
            map_segment(memory, file, &segment, most)?;
            end = end.max(segment.addr + segment.mem_len);
            let offset = self.header.table_offset as usize;
            if (segment.file_offset..segment.file_offset + segment.file_len).contains(&offset) {
                table = segment.addr + (offset - segment.file_offset);
            }
        }
        Ok((end, table))
    }
}

/// Puts a program into new memory, with the one that loads its libraries if it needs that.
fn fill(memory: &Memory, file: &Arc<MappedFile>, given: &Given) -> Result<Start, ExecError> {
    let headers = Headers::read(file)?;
    let range = headers.range()?;
    let interpreter = headers.interpreter(file)?;
    let is_movable = headers.header.is_movable;
    let is_for_linux = is_movable || interpreter.is_some() || range.start < FIRST_OWN_ADDRESS;
    memory.change(|space| space.allows_new_code = is_for_linux);
    let base = match is_movable {
        true => memory.change(|space| space.program_base(MOVABLE_PROGRAM)),
        false => 0,
    };
    let (end, table) = headers.load(memory, file, base, MMAP_START)?;
    memory.change(|space| space.start_heap_after(end));

    let own_entry = headers.header.entry.wrapping_add(base);
    let mut entry = own_entry;
    let mut interpreter_base = 0;
    if let Some(path) = interpreter {
        let place = At {
            path: &path,
            ..given.place
        };
        let (_, file) = fs::open_program(place, given.credentials)?;
        let headers = Headers::read(&file)?;
        if headers.header.is_movable {
            let len = headers.range()?.end;
            let gap = memory.change(|space| Ok::<_, PagingError>(space.find_gap(len)))?;
            interpreter_base = gap.ok_or(ExecError::InvalidImage)?;
        }
        headers.load(memory, &file, interpreter_base, usize::MAX)?;
        entry = headers.header.entry.wrapping_add(interpreter_base);
    }
    if !is_for_linux {
        map_syscall_trampoline(memory)?;
    }
    // Without any segment, there is nothing at this address either.
    memory.prepare(entry, 1, UserAccess::Execute)?;
    let facts = Facts {
        table,
        entry_len: headers.header.entry_len,
        entry_count: headers.header.table_len / headers.header.entry_len,
        interpreter_base,
        entry: own_entry,
        clock: memory.change(AddressSpace::map_clock)?,
    };
    let stack = set_up_stack(memory, given, &facts)?;
    Ok(Start {
        entry: entry as u64,
        is_for_linux,
        // Our own programs begin like a function that was called.
        stack_top: if is_for_linux {
            stack.top
        } else {
            stack.top - size_of::<usize>()
        },
        argc: given.args.len(),
        argv_ptr: stack.argv_ptr,
        envp_ptr: stack.envp_ptr,
    })
}

/// A file that ends too early is no program.
fn read_exactly(file: &MappedFile, offset: u64, output: &mut [u8]) -> Result<(), ExecError> {
    if file.read_at(offset, output)? == output.len() {
        Ok(())
    } else {
        Err(ExecError::InvalidImage)
    }
}

/// As on Linux.
const MAX_SHEBANG_DEPTH: usize = 5;
/// The first line of a script counts up to here, as on Linux.
const SCRIPT_LINE_MAX: usize = 256;

fn trim_ascii_bytes(mut bytes: &[u8]) -> &[u8] {
    while bytes
        .first()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t'))
    {
        bytes = &bytes[1..];
    }
    while bytes
        .last()
        .is_some_and(|byte| matches!(*byte, b' ' | b'\t' | b'\r'))
    {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn copy_argument(value: &[u8]) -> Result<Vec<u8>, ExecError> {
    let mut copy = Vec::new();
    copy.try_reserve_exact(value.len())
        .map_err(|_| ExecError::OutOfMemory)?;
    copy.extend_from_slice(value);
    Ok(copy)
}

fn try_exec_string(value: &str) -> Result<String, ExecError> {
    let mut string = String::new();
    string
        .try_reserve_exact(value.len())
        .map_err(|_| ExecError::OutOfMemory)?;
    string.push_str(value);
    Ok(string)
}

fn parse_shebang(
    path: &str,
    data: &[u8],
    args: &[Vec<u8>],
) -> Result<Option<(String, Vec<Vec<u8>>)>, ExecError> {
    if !data.starts_with(b"#!") {
        return Ok(None);
    }
    let end = data[2..]
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|offset| offset + 2)
        .unwrap_or(data.len());
    let line = trim_ascii_bytes(&data[2..end]);
    if line.is_empty() {
        return Ok(None);
    }
    let split = line
        .iter()
        .position(|byte| matches!(*byte, b' ' | b'\t'))
        .unwrap_or(line.len());
    let interpreter = trim_ascii_bytes(&line[..split]);
    if interpreter.is_empty() {
        return Ok(None);
    }
    let interpreter = match core::str::from_utf8(interpreter) {
        Ok(interpreter) => interpreter,
        Err(_) => return Ok(None),
    };
    let optional = if split < line.len() {
        let optional = trim_ascii_bytes(&line[split..]);
        if optional.is_empty() {
            None
        } else {
            Some(optional)
        }
    } else {
        None
    };
    let mut script_args = Vec::new();
    script_args
        .try_reserve_exact(args.len() + 2)
        .map_err(|_| ExecError::OutOfMemory)?;
    script_args.push(copy_argument(interpreter.as_bytes())?);
    if let Some(optional) = optional {
        script_args.push(copy_argument(optional)?);
    }
    script_args.push(copy_argument(path.as_bytes())?);
    for arg in args.iter().skip(1) {
        script_args.push(copy_argument(arg)?);
    }
    Ok(Some((try_exec_string(interpreter)?, script_args)))
}

/// Puts on the stack what Linux has there: the number of arguments, pointers to them and to the
/// environment, and pairs of numbers with facts. The texts follow after that.
fn set_up_stack(memory: &Memory, given: &Given, facts: &Facts) -> Result<StackSetup, ExecError> {
    let texts = given.args.iter().chain(given.env);
    let bytes: usize = texts.map(|text| text.len() + 1 + size_of::<usize>()).sum();
    // As on Linux, the program keeps at least three quarters of its stack.
    if bytes > MAX_ARGUMENT_BYTES.min(given.stack_len / 4) {
        return Err(ExecError::TooManyArguments);
    }
    let mut sp = memory.change(|space| {
        space.map_stack(given.stack_len)?;
        Ok::<_, PagingError>(space.first_stack_pointer())
    })?;
    let path = push_stack_string(memory, &mut sp, given.place.path)?;
    let platform = push_stack_string(memory, &mut sp, "x86_64")?;
    let mut random = [0; 16];
    entropy::fill_random(&mut random);
    sp -= random.len();
    memory.write(sp, &random)?;
    let random = sp;

    let facts = facts.pairs(&given.credentials, path, platform, random);
    let mut words = Vec::new();
    // The number of arguments, and a zero after each of the two lists.
    let count = 3 + given.args.len() + given.env.len() + 2 * facts.len();
    words
        .try_reserve_exact(count)
        .map_err(|_| ExecError::OutOfMemory)?;
    words.push(given.args.len());
    // The texts follow each other in this order, because programs that show another name in the
    // list of processes write over all of them at once.
    let texts = given.args.iter().chain(given.env);
    sp -= texts.map(|text| text.len() + 1).sum::<usize>();
    let mut place = sp;
    for list in [given.args, given.env] {
        for text in list {
            // The byte after it is already zero, because the stack is new.
            memory.write(place, text)?;
            words.push(place);
            place += text.len() + 1;
        }
        words.push(0);
    }
    words.extend(facts.into_iter().flatten());

    let top = sp
        .checked_sub(words.len() * size_of::<usize>())
        .ok_or(ExecError::OutOfMemory)?
        & !0xf;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(words.len() * size_of::<usize>())
        .map_err(|_| ExecError::OutOfMemory)?;
    bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
    memory.write(top, &bytes)?;
    let argv_ptr = top + size_of::<usize>();
    Ok(StackSetup {
        top,
        argv_ptr,
        envp_ptr: argv_ptr + (given.args.len() + 1) * size_of::<usize>(),
    })
}

impl Facts {
    /// With the numbers that Linux has for them, and a zero at the end.
    fn pairs(
        &self,
        credentials: &Credentials,
        path: usize,
        platform: usize,
        random: usize,
    ) -> [[usize; 2]; 19] {
        /// The unit of times in `/proc` and of `times`.
        const TICKS_PER_SECOND: usize = 100;
        let user = |id: u32| id as usize;
        // Then the C library ignores variables that could make it run something else.
        let has_more_rights =
            credentials.euid != credentials.uid || credentials.egid != credentials.gid;
        [
            [3, self.table],
            [4, self.entry_len],
            [5, self.entry_count],
            [6, FRAME_SIZE],
            [7, self.interpreter_base],
            [8, 0],
            [9, self.entry],
            [11, user(credentials.uid)],
            [12, user(credentials.euid)],
            [13, user(credentials.gid)],
            [14, user(credentials.egid)],
            [15, platform],
            [16, __cpuid(1).edx as usize],
            [17, TICKS_PER_SECOND],
            [23, has_more_rights.into()],
            [25, random],
            [31, path],
            [33, self.clock],
            [0, 0],
        ]
    }
}

fn push_stack_string(memory: &Memory, sp: &mut usize, text: &str) -> Result<usize, ExecError> {
    let bytes = text.as_bytes();
    *sp = sp
        .checked_sub(bytes.len().checked_add(1).ok_or(ExecError::OutOfMemory)?)
        .ok_or(ExecError::OutOfMemory)?;
    // The byte after it is already zero, because the stack is new.
    memory.write(*sp, bytes)?;
    Ok(*sp)
}

fn map_syscall_trampoline(memory: &Memory) -> Result<(), ExecError> {
    let mut code = [0xcc; SYSCALL_TRAMPOLINE_STUBS.len() * SYSCALL_TRAMPOLINE_STRIDE];
    for (place, stub) in code
        .chunks_exact_mut(SYSCALL_TRAMPOLINE_STRIDE)
        .zip(SYSCALL_TRAMPOLINE_STUBS)
    {
        place[..stub.len()].copy_from_slice(stub);
    }
    let start = SYSCALL_TRAMPOLINE_BASE;
    memory.change(|space| {
        let range = start..start + FRAME_SIZE;
        space.map_new(range, UserProtection::ReadWrite, Backing::Private)
    })?;
    memory.write(start, &code)?;
    memory.change(|space| space.protect(start, FRAME_SIZE, UserProtection::ReadExecute))?;
    Ok(())
}

/// Puts a segment into memory. Its pages come from the file when they are first used.
fn map_segment(
    memory: &Memory,
    file: &Arc<MappedFile>,
    segment: &Segment,
    most: usize,
) -> Result<(), ExecError> {
    if segment.mem_len == 0 {
        return Ok(());
    }
    let protection = match (segment.is_writable, segment.is_executable) {
        (true, true) if memory.change(|space| space.allows_new_code) => UserProtection::Everything,
        (true, true) => return Err(ExecError::InvalidImage),
        (true, false) => UserProtection::ReadWrite,
        (false, true) => UserProtection::ReadExecute,
        (false, false) => UserProtection::ReadOnly,
    };
    let start = paging::align_down(segment.addr, FRAME_SIZE);
    let skip = segment.addr - start;
    let file_end = segment.addr + segment.file_len;
    let zeros_start = paging::align_up(file_end, FRAME_SIZE);
    let end = paging::checked_align_up(segment.addr + segment.mem_len, FRAME_SIZE)
        .filter(|end| *end <= most)
        .ok_or(ExecError::InvalidImage)?;
    // Only whole pages of the file can be mapped, and what follows in the last one must be
    // overwritten with zeros.
    let has_zeros = segment.mem_len > segment.file_len;
    if segment.file_offset % FRAME_SIZE != skip || has_zeros && !segment.is_writable {
        return copy_segment(memory, file, segment, start..end, protection);
    }
    memory.change(|space| {
        if segment.file_len > 0 {
            let backing = Backing::File {
                file: Arc::clone(file),
                offset: segment.file_offset - skip,
                is_shared: false,
            };
            space.map_new(start..zeros_start, protection, backing)?;
        }
        let zeros_start = if segment.file_len > 0 {
            zeros_start
        } else {
            start
        };
        if zeros_start < end {
            space.map_new(zeros_start..end, protection, Backing::Private)?;
        }
        Ok::<_, PagingError>(())
    })?;
    if has_zeros && segment.file_len > 0 && file_end < zeros_start {
        memory.write(file_end, &[0; FRAME_SIZE][..zeros_start - file_end])?;
    }
    Ok(())
}

/// Loads a segment whose place in the file does not fit to its address.
fn copy_segment(
    memory: &Memory,
    file: &MappedFile,
    segment: &Segment,
    range: Range<usize>,
    protection: UserProtection,
) -> Result<(), ExecError> {
    memory.change(|space| {
        space.map_new(range.clone(), UserProtection::ReadWrite, Backing::Private)
    })?;
    let mut buffer = [0; 512];
    let mut done = 0;
    while done < segment.file_len {
        let count = buffer.len().min(segment.file_len - done);
        let offset = (segment.file_offset + done) as u64;
        read_exactly(file, offset, &mut buffer[..count])?;
        memory.write(segment.addr + done, &buffer[..count])?;
        done += count;
    }
    memory.change(|space| space.protect(range.start, range.len(), protection))?;
    Ok(())
}
