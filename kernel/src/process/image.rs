//! Turns the file of a program into memory that is ready to run.

use alloc::{string::String, vec::Vec};

use crate::{
    fs::{self, At, VfsError},
    memory::{
        address_space::{
            AddressSpace, USER_HEAP_START, USER_STACK_BOTTOM, USER_STACK_TOP, UserAccess,
            UserProtection,
        },
        frame_allocator::FRAME_SIZE,
        paging::{self, PagingError},
    },
    security::{self, Credentials},
    userspace::elf,
};

/// Most memory that the arguments and the environment of a program can take, as
/// on Linux: a part of the stack.
pub const MAX_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
const SYSCALL_TRAMPOLINE_BASE: usize = 0x4000_0000;
const SYSCALL_TRAMPOLINE_STRIDE: usize = 0x20;
const SYSCALL_TRAMPOLINE_STUBS: [&[u8]; 7] = [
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
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecError {
    File(VfsError),
    InvalidImage,
    TooManyArguments,
    OutOfMemory,
}

impl From<PagingError> for ExecError {
    fn from(err: PagingError) -> Self {
        match err {
            PagingError::OutOfFrames
            | PagingError::RefcountOverflow
            | PagingError::RefcountUnavailable => Self::OutOfMemory,
            PagingError::AlreadyMapped | PagingError::NotMapped | PagingError::HugePage => {
                Self::InvalidImage
            }
        }
    }
}

impl From<elf::ElfError> for ExecError {
    fn from(err: elf::ElfError) -> Self {
        match err {
            elf::ElfError::TooSmall | elf::ElfError::BadMagic | elf::ElfError::OutOfBounds => {
                Self::InvalidImage
            }
            elf::ElfError::Unsupported => Self::InvalidImage,
        }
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

/// A program that is ready to run.
pub struct Image {
    pub name: String,
    pub address_space: AddressSpace,
    pub start: Start,
    pub credentials: Credentials,
}

/// Loads a program with the rights of a user, which setuid and setgid can change.
pub fn load(
    program: At,
    mut args: Vec<String>,
    env: &[String],
    mut credentials: Credentials,
) -> Result<Image, ExecError> {
    // Scripts name the program that runs them, which can be a script again.
    let mut path = String::from(program.path);
    let mut depth = 0;
    let (file, data) = loop {
        let at = At {
            path: &path,
            ..program
        };
        let (file, data) = fs::load_program(at, credentials).map_err(ExecError::File)?;
        let Some((interpreter, script_args)) = parse_shebang(&path, &data, &args)? else {
            break (file, data);
        };
        depth += 1;
        if depth > MAX_SHEBANG_DEPTH {
            return Err(ExecError::InvalidImage);
        }
        path = interpreter;
        args = script_args;
    };
    if !data.starts_with(b"\x7fELF") {
        return Err(ExecError::InvalidImage);
    }
    if file.mode.0 & security::SETUID != 0 {
        credentials.euid = file.owner;
    }
    if file.mode.0 & security::SETGID != 0 {
        credentials.egid = file.group;
    }
    credentials.suid = credentials.euid;
    credentials.sgid = credentials.egid;

    let mut address_space = AddressSpace::new().map_err(|_| ExecError::OutOfMemory)?;
    match fill(&mut address_space, &data, &args, env) {
        Ok(start) => Ok(Image {
            name: path,
            address_space,
            start,
            credentials,
        }),
        Err(err) => {
            address_space.destroy();
            Err(err)
        }
    }
}

fn fill(
    address_space: &mut AddressSpace,
    data: &[u8],
    args: &[String],
    env: &[String],
) -> Result<Start, ExecError> {
    let mut result = Ok(());
    let mut segments = 0;
    let entry = elf::for_each_load_segment(data, |segment| {
        if result.is_ok() {
            result = map_elf_segment(address_space, segment);
            segments += 1;
        }
    })?;
    result?;
    if segments == 0 {
        return Err(ExecError::InvalidImage);
    }
    map_syscall_trampoline(address_space)?;
    let entry_address = usize::try_from(entry).map_err(|_| ExecError::InvalidImage)?;
    address_space.prepare(entry_address, 1, UserAccess::Execute)?;
    let stack = set_up_stack(address_space, args, env)?;
    Ok(Start {
        entry,
        stack_top: stack.stack_top,
        argc: stack.argc,
        argv_ptr: stack.argv_ptr,
        envp_ptr: stack.envp_ptr,
    })
}

const MAX_SHEBANG_DEPTH: usize = 4;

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
    address_space: &mut AddressSpace,
    args: &[String],
    env: &[String],
) -> Result<StackSetup, ExecError> {
    let texts = args.iter().chain(env);
    let bytes: usize = texts.map(|text| text.len() + 1 + size_of::<usize>()).sum();
    if bytes > MAX_ARGUMENT_BYTES {
        return Err(ExecError::TooManyArguments);
    }
    address_space.map_new(USER_STACK_BOTTOM..USER_STACK_TOP, UserProtection::ReadWrite)?;

    let mut sp = USER_STACK_TOP;
    let mut push_all = |texts: &[String]| {
        let mut pointers = Vec::new();
        pointers
            .try_reserve_exact(texts.len())
            .map_err(|_| ExecError::OutOfMemory)?;
        for text in texts {
            pointers.push(push_stack_string(address_space, &mut sp, text)?);
        }
        Ok::<_, ExecError>(pointers)
    };
    let arg_ptrs = push_all(args)?;
    let env_ptrs = push_all(env)?;
    sp &= !0xf;
    let envp_ptr = push_stack_pointers(address_space, &mut sp, &env_ptrs)?;
    let argv_ptr = push_stack_pointers(address_space, &mut sp, &arg_ptrs)?;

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
    address_space: &mut AddressSpace,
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
    address_space.write(*sp, &list)?;
    Ok(*sp)
}

fn push_stack_string(
    address_space: &mut AddressSpace,
    sp: &mut usize,
    text: &str,
) -> Result<usize, ExecError> {
    let bytes = text.as_bytes();
    *sp = sp
        .checked_sub(bytes.len().checked_add(1).ok_or(ExecError::OutOfMemory)?)
        .ok_or(ExecError::OutOfMemory)?;
    // The byte after it is already zero, because the stack is new.
    address_space.write(*sp, bytes)?;
    Ok(*sp)
}

fn map_syscall_trampoline(address_space: &mut AddressSpace) -> Result<(), ExecError> {
    let mut code = [0xcc; SYSCALL_TRAMPOLINE_STUBS.len() * SYSCALL_TRAMPOLINE_STRIDE];
    for (place, stub) in code
        .chunks_exact_mut(SYSCALL_TRAMPOLINE_STRIDE)
        .zip(SYSCALL_TRAMPOLINE_STUBS)
    {
        place[..stub.len()].copy_from_slice(stub);
    }
    let range = SYSCALL_TRAMPOLINE_BASE..SYSCALL_TRAMPOLINE_BASE + FRAME_SIZE;
    address_space.map_new(range, UserProtection::ReadWrite)?;
    address_space.write(SYSCALL_TRAMPOLINE_BASE, &code)?;
    address_space.protect(
        SYSCALL_TRAMPOLINE_BASE,
        FRAME_SIZE,
        UserProtection::ReadExecute,
    )?;
    Ok(())
}

fn map_elf_segment(
    address_space: &mut AddressSpace,
    segment: elf::SegmentView<'_>,
) -> Result<(), ExecError> {
    const PF_X: u32 = 0x1;
    const PF_W: u32 = 0x2;

    if segment.mem_size == 0 {
        return Ok(());
    }
    let end = segment
        .vaddr
        .checked_add(segment.mem_size)
        .and_then(|end| paging::checked_align_up(end, FRAME_SIZE))
        .filter(|end| *end <= USER_HEAP_START)
        .ok_or(ExecError::InvalidImage)?;
    if segment.file_bytes.len() > segment.mem_size {
        return Err(ExecError::InvalidImage);
    }
    let protection = match (segment.flags & PF_W != 0, segment.flags & PF_X != 0) {
        (true, true) => return Err(ExecError::InvalidImage),
        (true, false) => UserProtection::ReadWrite,
        (false, true) => UserProtection::ReadExecute,
        (false, false) => UserProtection::ReadOnly,
    };
    let start = paging::align_down(segment.vaddr, FRAME_SIZE);
    address_space.map_new(start..end, UserProtection::ReadWrite)?;
    address_space.write(segment.vaddr, segment.file_bytes)?;
    if protection != UserProtection::ReadWrite {
        address_space.protect(start, end - start, protection)?;
    }
    Ok(())
}
