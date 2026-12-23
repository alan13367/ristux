pub mod elf;

use core::{arch::global_asm, ptr};

use alloc::{string::String, vec::Vec};

use crate::{
    fs::{self, OpenOptions, Terminal},
    process,
    security::Credentials,
};

global_asm!(
    r#"
.global user_enter_with_return
.type user_enter_with_return, @function
user_enter_with_return:
    mov r10, [rsp + 8]
    mov [rdi], rsp
    lea rax, [rip + .Luser_enter_return]
    mov [rdi + 8], rax
    mov [rdi + 16], rbx
    mov [rdi + 24], rbp
    mov [rdi + 32], r12
    mov [rdi + 40], r13
    mov [rdi + 48], r14
    mov [rdi + 56], r15
    push r8
    push rdx
    pushfq
    push rcx
    push rsi
    mov rdi, r9
    mov rsi, r10
    iretq
.Luser_enter_return:
    ret
"#
);

unsafe extern "C" {
    fn user_enter_with_return(
        context: *mut UserReturnContext,
        entry: u64,
        stack_top: u64,
        user_cs: u64,
        user_ss: u64,
        argc: u64,
        argv: u64,
    );
}

static mut USER_RETURN_CONTEXT: UserReturnContext = UserReturnContext::empty();

#[repr(C)]
struct UserReturnContext {
    rsp: u64,
    rip: u64,
    rbx: u64,
    rbp: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
}

impl UserReturnContext {
    const fn empty() -> Self {
        Self {
            rsp: 0,
            rip: 0,
            rbx: 0,
            rbp: 0,
            r12: 0,
            r13: 0,
            r14: 0,
            r15: 0,
        }
    }
}

pub fn init() {
    crate::arch::x86_64::gdt::init_user_segments();
    crate::syscall::init();
}

/// Starts the first program. Returns if it cannot run.
pub fn run_init(path: &str) {
    let pid = process::INIT_PID;
    process::set_current(pid);
    for (path, write) in [
        ("/dev/tty", false),
        ("/dev/console", true),
        ("/dev/console", true),
    ] {
        let options = OpenOptions {
            read: !write,
            write,
            terminal: Some(Terminal::Console),
            ..OpenOptions::default()
        };
        let result = fs::open(path.into(), options, Credentials::root())
            .and_then(|file| process::add_file(file, false));
        if let Err(err) = result {
            crate::println!("Cannot open {}: {}.", path, err);
        }
    }
    let name = String::from(path);
    let program = match process::exec(pid, None, name.clone(), Vec::from([name]), &[]) {
        Ok(program) => program,
        Err(err) => {
            crate::println!("Cannot run {}: {:?}.", path, err);
            return;
        }
    };
    unsafe {
        enter_user_mode_returning(
            program.entry as usize,
            program.stack_top,
            program.argc,
            program.argv_ptr,
        );
    }
}

unsafe fn enter_user_mode_returning(entry: usize, stack_top: usize, argc: usize, argv: usize) {
    let user_cs = crate::arch::x86_64::gdt::user_code_selector() as u64;
    let user_ss = crate::arch::x86_64::gdt::user_data_selector() as u64;

    unsafe {
        user_enter_with_return(
            ptr::addr_of_mut!(USER_RETURN_CONTEXT),
            entry as u64,
            stack_top as u64,
            user_cs,
            user_ss,
            argc as u64,
            argv as u64,
        );
    }
}
