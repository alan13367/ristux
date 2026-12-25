//! Turns the file of a program into memory that is ready to run.

use alloc::{string::String, sync::Arc, vec::Vec};
use core::ops::Range;

use super::{Memory, Unusable, limits::Limits};
use crate::{
    fs::{self, At, MappedFile, VfsError},
    memory::{
        address_space::{
            AddressSpace, Backing, MMAP_START, USER_STACK_TOP, UserAccess, UserProtection,
        },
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

/// What the registers of the program must contain at its start.
#[derive(Clone, Copy)]
pub struct Start {
    pub entry: u64,
    pub stack_top: usize,
    pub argc: usize,
    pub argv_ptr: usize,
    pub envp_ptr: usize,
}

struct StackSetup {
    stack_top: usize,
    argc: usize,
    argv_ptr: usize,
    envp_ptr: usize,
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

fn joined(texts: &[String]) -> Arc<[u8]> {
    /// Only a part of very many arguments is kept.
    const MOST: usize = 128 * 1024;
    let mut all = Vec::new();
    for text in texts {
        let left = MOST - all.len();
        if text.len() >= left {
            break;
        }
        all.extend_from_slice(text.as_bytes());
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
}

/// Loads a program with the rights of a user, which setuid and setgid can change.
pub fn load(
    program: At,
    mut args: Vec<String>,
    env: &[String],
    mut credentials: Credentials,
    limits: &Limits,
) -> Result<Image, ExecError> {
    // Scripts name the program that runs them, which can be a script again.
    let mut path = String::from(program.path);
    let mut depth = 0;
    let mut start = [0; SCRIPT_LINE_MAX];
    let (metadata, file) = loop {
        let at = At {
            path: &path,
            ..program
        };
        let (metadata, file) = fs::open_program(at, credentials)?;
        let len = file.read_at(0, &mut start)?;
        let Some((interpreter, script_args)) = parse_shebang(&path, &start[..len], &args)? else {
            break (metadata, file);
        };
        depth += 1;
        if depth > MAX_SHEBANG_DEPTH {
            return Err(VfsError::TooManySymlinks.into());
        }
        path = interpreter;
        args = script_args;
    };
    // In a sandbox nobody gets more rights.
    let is_free = credentials.sandbox.is_none();
    if is_free && metadata.mode.0 & security::SETUID != 0 {
        credentials.euid = metadata.owner;
    }
    if is_free && metadata.mode.0 & security::SETGID != 0 {
        credentials.egid = metadata.group;
    }
    credentials.suid = credentials.euid;
    credentials.sgid = credentials.egid;

    let memory = Memory::new(AddressSpace::new().map_err(|_| ExecError::OutOfMemory)?);
    memory.change(|space| space.limits = limits.memory());
    if let Some(sandbox) = credentials.sandbox {
        memory.join(sandbox.place());
    }
    let start = fill(&memory, &file, &args, env, limits.stack_len())?;
    Ok(Image {
        // A script has its own name, and not that of the program that runs it.
        name: short_name(program.path),
        program: Program {
            path: file.path().unwrap_or(path).into(),
            arguments: joined(&args),
            environment: joined(env),
        },
        memory,
        start,
        credentials,
    })
}

fn fill(
    memory: &Memory,
    file: &Arc<MappedFile>,
    args: &[String],
    env: &[String],
    stack_len: usize,
) -> Result<Start, ExecError> {
    let mut header = [0; elf::HEADER_LEN];
    read_exactly(file, 0, &mut header)?;
    let header = elf::Header::parse(&header)?;
    let mut table = Vec::new();
    table
        .try_reserve_exact(header.table_len)
        .map_err(|_| ExecError::OutOfMemory)?;
    table.resize(header.table_len, 0);
    read_exactly(file, header.table_offset, &mut table)?;
    let file_size = file.size()?;
    let mut end = 0;
    for segment in header.segments(&table) {
        let segment = segment?;
        // Otherwise the program would fail later, when it uses what is missing.
        if (segment.file_offset + segment.file_len) as u64 > file_size {
            return Err(ExecError::InvalidImage);
        }
        map_segment(memory, file, &segment)?;
        end = end.max(segment.addr + segment.mem_len);
    }
    memory.change(|space| space.start_heap_after(end));
    map_syscall_trampoline(memory)?;
    // Without any segment, there is nothing at this address either.
    memory.prepare(header.entry, 1, UserAccess::Execute)?;
    let stack = set_up_stack(memory, args, env, stack_len)?;
    Ok(Start {
        entry: header.entry as u64,
        stack_top: stack.stack_top,
        argc: stack.argc,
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
    args: &[String],
) -> Result<Option<(String, Vec<String>)>, ExecError> {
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
            match core::str::from_utf8(optional) {
                Ok(optional) => Some(optional),
                Err(_) => return Ok(None),
            }
        }
    } else {
        None
    };
    let mut script_args = Vec::new();
    script_args
        .try_reserve_exact(args.len() + 2)
        .map_err(|_| ExecError::OutOfMemory)?;
    script_args.push(try_exec_string(interpreter)?);
    if let Some(optional) = optional {
        script_args.push(try_exec_string(optional)?);
    }
    script_args.push(try_exec_string(path)?);
    for arg in args.iter().skip(1) {
        script_args.push(try_exec_string(arg)?);
    }
    Ok(Some((try_exec_string(interpreter)?, script_args)))
}

fn set_up_stack(
    memory: &Memory,
    args: &[String],
    env: &[String],
    stack_len: usize,
) -> Result<StackSetup, ExecError> {
    let texts = args.iter().chain(env);
    let bytes: usize = texts.map(|text| text.len() + 1 + size_of::<usize>()).sum();
    // As on Linux, the program keeps at least three quarters of its stack.
    if bytes > MAX_ARGUMENT_BYTES.min(stack_len / 4) {
        return Err(ExecError::TooManyArguments);
    }
    memory.change(|space| space.map_stack(stack_len))?;

    let mut sp = USER_STACK_TOP;
    let mut push_all = |texts: &[String]| {
        let mut pointers = Vec::new();
        pointers
            .try_reserve_exact(texts.len())
            .map_err(|_| ExecError::OutOfMemory)?;
        for text in texts {
            pointers.push(push_stack_string(memory, &mut sp, text)?);
        }
        Ok::<_, ExecError>(pointers)
    };
    let arg_ptrs = push_all(args)?;
    let env_ptrs = push_all(env)?;
    sp &= !0xf;
    let envp_ptr = push_stack_pointers(memory, &mut sp, &env_ptrs)?;
    let argv_ptr = push_stack_pointers(memory, &mut sp, &arg_ptrs)?;

    sp = (sp & !0xf).checked_sub(8).ok_or(ExecError::OutOfMemory)?;
    Ok(StackSetup {
        stack_top: sp,
        argc: args.len(),
        argv_ptr,
        envp_ptr,
    })
}

/// Puts a list that ends with a null pointer on the stack.
fn push_stack_pointers(
    memory: &Memory,
    sp: &mut usize,
    pointers: &[usize],
) -> Result<usize, ExecError> {
    let bytes = (pointers.len() + 1) * size_of::<usize>();
    *sp = sp.checked_sub(bytes).ok_or(ExecError::OutOfMemory)?;
    let mut list = Vec::new();
    list.try_reserve_exact(bytes)
        .map_err(|_| ExecError::OutOfMemory)?;
    for pointer in pointers.iter().chain(&[0]) {
        list.extend_from_slice(&pointer.to_le_bytes());
    }
    memory.write(*sp, &list)?;
    Ok(*sp)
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
) -> Result<(), ExecError> {
    if segment.mem_len == 0 {
        return Ok(());
    }
    let protection = match (segment.is_writable, segment.is_executable) {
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
        .filter(|end| *end <= MMAP_START)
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
