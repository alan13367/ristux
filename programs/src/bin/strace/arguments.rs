//! Prints the arguments and the result of a call.

use crate::{
    calls::{Arg, Call, Gives},
    names,
    print::{self, Printer, flags, number, one, pointer},
};

pub type Args = [u64; 6];

/// The result of a call, once it is there.
#[derive(Clone, Copy)]
pub struct Outcome {
    pub value: i64,
    pub is_error: bool,
}

const CREATE: u64 = 0o100;
const TMPFILE: u64 = 0o20000000;
const FUTEX_PRIVATE: u64 = 0x80;
const FUTEX_REAL_TIME: u64 = 0x100;

fn option_names(level: u64) -> names::Names {
    match level {
        0 => names::IP_OPTION,
        1 => names::SOCKET_OPTION,
        6 => names::TCP_OPTION,
        41 => names::IPV6_OPTION,
        _ => &[],
    }
}

/// The places of those arguments that mean something. Many calls have some only for certain
/// values of the ones before.
pub fn shown(call: &Call, args: &Args) -> Vec<usize> {
    let all = 0..call.args.len();
    let first = |count: usize| (0..count).collect();
    let opens = |flags: u64| flags & (CREATE | TMPFILE & !0o200000) != 0;
    match call.name {
        "open" if !opens(args[1]) => first(2),
        "openat" if !opens(args[2]) => first(3),
        "fcntl" if [1, 3, 9, 11, 1032, 1034].contains(&args[1]) => first(2),
        "mremap" if args[3] & 6 == 0 => first(4),
        "futex" => match args[1] & 0x7f {
            0 => first(4),
            1 => first(3),
            3 => first(5),
            6 => vec![0, 1, 3],
            7 | 8 => first(2),
            9 => vec![0, 1, 2, 3, 5],
            10 => vec![0, 1, 2, 5],
            _ => first(6),
        },
        "prctl" => match args[0] {
            3 | 7 | 16 | 21 | 30 if args[0] != 16 => first(1),
            38 | 39 | 47 | 0x5356_4d41 => first(5),
            22 => first(3),
            _ => first(2),
        },
        "clone" => {
            const HAS_MORE: u64 = 0x0100_0000 | 0x0020_0000 | 0x0010_0000 | 0x0008_0000 | 0x1000;
            if args[0] & HAS_MORE != 0 {
                first(2)
            } else {
                first(1)
            }
        }
        "mknod" if !matches!(args[1] & 0o170000, 0o20000 | 0o60000) => first(2),
        "mknodat" if !matches!(args[2] & 0o170000, 0o20000 | 0o60000) => first(3),
        "arch_prctl" if args[0] == 0x1011 => first(1),
        _ => all.collect(),
    }
}

/// Whether an argument says something only after the call.
pub fn is_late(call: &Call, index: usize, args: &Args) -> bool {
    match call.args[index] {
        Arg::Output
        | Arg::TextOutput
        | Arg::Random
        | Arg::Stat
        | Arg::Statx
        | Arg::Statfs
        | Arg::TimeOutput
        | Arg::TimeLeft
        | Arg::MicroTimeOutput
        | Arg::TimerOutput
        | Arg::MicroTimerOutput
        | Arg::BuffersOutput
        | Arg::MessageOutput
        | Arg::AddressOutput
        | Arg::AddressLength
        | Arg::Numbers(_)
        | Arg::UserOutput
        | Arg::GroupsOutput
        | Arg::Pipe
        | Arg::ActionOutput
        | Arg::MaskOutput
        | Arg::SignalInformation
        | Arg::SignalStackOutput
        | Arg::Status
        | Arg::Usage
        | Arg::LimitOutput
        | Arg::EpollEvents
        | Arg::Entries
        | Arg::SystemName
        | Arg::SystemInformation
        | Arg::ProcessorsOutput
        | Arg::SocketValueOutput
        | Arg::SocketValueLength
        | Arg::CloneRest => true,
        // Those that give something
        Arg::ControlArgument => matches!(args[1], 5 | 36),
        Arg::DeviceArgument => matches!(
            args[1],
            0x5401
                | 0x802c_542a
                | 0x540f
                | 0x5413
                | 0x541b
                | 0x5411
                | 0x5429
                | 0x5430
                | 0x8008_1272
        ),
        _ => false,
    }
}

fn futex(value: u64) -> String {
    let name = one(value & 0x7f, names::FUTEX, "FUTEX_???");
    let private = if value & FUTEX_PRIVATE != 0 {
        "_PRIVATE"
    } else {
        ""
    };
    let clock = match value & FUTEX_REAL_TIME {
        0 => "",
        _ => "|FUTEX_CLOCK_REALTIME",
    };
    format!("{name}{private}{clock}")
}

/// The kind of a socket, together with flags.
fn socket_kind(value: u64) -> String {
    let name = one(value & 0xf, names::SOCKET, "SOCK_???");
    match value & !0xf {
        0 => name,
        rest => format!("{name}|{}", flags(rest, names::SOCKET_FLAGS, "SOCK_???")),
    }
}

fn clone_start(args: &Args) -> String {
    let (kinds, signal) = (args[0] & !0xff, args[0] & 0xff);
    let mut text = format!("child_stack={}, flags=", pointer(args[1]));
    match (kinds, signal) {
        (0, 0) => text += "0",
        (0, _) => {}
        _ => text += &flags(kinds, names::CLONE, "CLONE_???"),
    }
    if signal != 0 {
        text += if kinds != 0 { "|" } else { "" };
        text += &print::signal(signal);
    }
    text
}

fn clone_end(out: &mut Printer, args: &Args) {
    let (child, thread) = match cfg!(target_arch = "x86_64") {
        true => (args[3], args[4]),
        false => (args[4], args[3]),
    };
    let name = |out: &mut Printer, name: &str| out.put(format!(", {name}"));
    if args[0] & 0x0010_0000 != 0 {
        name(out, "parent_tid=");
        out.numbers(args[2], 4);
    }
    if args[0] & 0x0008_0000 != 0 {
        name(out, "tls=");
        out.put(number(thread));
    }
    if args[0] & 0x0120_0000 != 0 {
        name(out, "child_tidptr=");
        out.put(pointer(child));
    }
}

fn process_argument(out: &mut Printer, index: usize, args: &Args) {
    let value = args[index];
    let text = match (args[0], index) {
        (15 | 16, 1) => return out.text(value),
        (1, 1) => print::signal(value),
        (2, 1) => return out.numbers(value, 4),
        (4, 1) => one(
            value,
            &[(0, "SUID_DUMP_DISABLE"), (1, "SUID_DUMP_USER")],
            "?",
        ),
        (22, 1) => one(
            value,
            &[(1, "SECCOMP_MODE_STRICT"), (2, "SECCOMP_MODE_FILTER")],
            "SECCOMP_MODE_???",
        ),
        (22, 2) => pointer(value),
        (23 | 24, 1) => match names::CAPABILITY.get(value as usize) {
            Some(name) => format!("CAP_{name}"),
            None => format!("{} /* CAP_??? */", number(value)),
        },
        (38 | 39, _) => value.to_string(),
        _ => number(value),
    };
    out.put(text);
}

fn control_argument(out: &mut Printer, args: &Args) {
    let value = args[2];
    match args[1] {
        0 | 8 | 1030 | 1031 => out.put((value as i32).to_string()),
        2 => out.put(flags(value, names::FD, "FD_???")),
        4 => out.put(open_flags(value)),
        5 | 36 => out.lock(value, true),
        6 | 7 | 37 | 38 => out.lock(value, false),
        10 => out.put(print::signal(value)),
        1033 => out.put(flags(value, names::SEALS, "F_SEAL_???")),
        _ => out.put(number(value)),
    }
}

fn device_argument(out: &mut Printer, args: &Args, is_done: bool) {
    let value = args[2];
    match args[1] {
        0x5401..=0x5404 | 0x802c_542a => out.terminal(value),
        0x5413 | 0x5414 => out.window_size(value),
        0x540f | 0x5410 | 0x541b | 0x5421 | 0x5411 | 0x5429 | 0x5430 | 0x5431 | 0x5452
            if is_done || !matches!(args[1], 0x540f | 0x541b) =>
        {
            out.numbers(value, 4);
        }
        0x8008_1272 => out.numbers(value, 8),
        0x4004_9409 => out.file(value as i32),
        0x540b => out.put(one(
            value,
            &[(0, "TCIFLUSH"), (1, "TCOFLUSH"), (2, "TCIOFLUSH")],
            "TC???",
        )),
        0x5409 | 0x540e | 0x5606 | 0x5607 => out.put(value.to_string()),
        _ => out.put(number(value)),
    }
}

/// The number for a device, which has a direction, a letter, a number, and a size.
fn device_request(value: u64) -> String {
    let value = value & 0xffff_ffff;
    if let Some((_, name)) = names::IOCTL.iter().find(|(known, _)| *known == value) {
        return (*name).into();
    }
    let direction = match value >> 30 {
        0 => "_IOC_NONE",
        1 => "_IOC_WRITE",
        2 => "_IOC_READ",
        _ => "_IOC_READ|_IOC_WRITE",
    };
    format!(
        "_IOC({direction}, {}, {}, {})",
        number(value >> 8 & 0xff),
        number(value & 0xff),
        number(value >> 16 & 0x3fff)
    )
}

pub fn open_flags(value: u64) -> String {
    let access = ["O_RDONLY", "O_WRONLY", "O_RDWR", "O_ACCMODE"][value as usize & 3];
    match value & !3 {
        0 => access.into(),
        rest => format!("{access}|{}", flags(rest, names::OPEN, "O_???")),
    }
}

fn user(value: u64) -> String {
    (value as i32).to_string()
}

/// Prints one argument. After the call, `outcome` is there.
pub fn print(out: &mut Printer, call: &Call, index: usize, args: &Args, outcome: Option<Outcome>) {
    let value = args[index];
    let has_failed = outcome.is_none_or(|outcome| outcome.is_error);
    let result = outcome.map_or(0, |outcome| outcome.value.max(0) as usize);
    // What the call did not fill is only an address.
    if has_failed && is_late(call, index, args) {
        let is_input = matches!(
            call.args[index],
            Arg::Numbers(_) | Arg::AddressLength | Arg::SocketValueLength | Arg::CloneRest
        );
        // After a signal, a sleep says how much was left.
        let is_left = matches!(call.args[index], Arg::TimeLeft)
            && outcome.is_some_and(|outcome| matches!(outcome.value, -516 | -4));
        if !is_input && !is_left {
            out.put(pointer(value));
            return;
        }
    }
    let hex = out.style.hex;
    let text = match call.args[index] {
        Arg::Int => (value as i32).to_string(),
        Arg::Long => (value as i64).to_string(),
        Arg::Unsigned => value.to_string(),
        Arg::Hex | Arg::Offset => number(value),
        Arg::Mode if matches!(call.name, "mknod" | "mknodat") => print::mode(value as u32),
        Arg::Mode => print::octal(value & 0xffff),
        Arg::Pointer => pointer(value),
        Arg::File => return out.file(value as i32),
        Arg::Directory => return out.directory(value as i32),
        Arg::Path => return out.path(value),
        Arg::Text => return out.text(value),
        Arg::Input(length) => return out.bytes(value, args[length] as usize, hex),
        Arg::Output => return out.bytes(value, result, hex),
        Arg::TextOutput => return out.path(value),
        Arg::Random => return out.bytes(value, result, 2),
        Arg::Flags(names, unknown) => flags(value & 0xffff_ffff, names, unknown),
        Arg::One(names, unknown) => one(value & 0xffff_ffff, names, unknown),
        Arg::Open if matches!(call.name, "dup3" | "pipe2") => {
            flags(value & 0xffff_ffff, names::OPEN, "O_???")
        }
        Arg::Open => open_flags(value & 0xffff_ffff),
        Arg::Protection => flags(value, names::PROT, "PROT_???"),
        Arg::Arguments => return out.texts(value),
        Arg::Environment => return out.environment(value),
        Arg::Stat => return out.stat(value),
        Arg::Statx => return out.statx(value),
        Arg::StatxFlags => {
            let how = one(value & 0x6000, names::STATX_SYNC, "AT_STATX_???");
            match value & 0xffff_9fff {
                0 => how,
                rest => format!("{how}|{}", flags(rest, names::STATX, "AT_???")),
            }
        }
        Arg::Statfs => return out.statfs(value),
        Arg::Time | Arg::TimeOutput => return out.time(value, "nsec"),
        Arg::TimeLeft if outcome.is_some_and(|outcome| !outcome.is_error) => pointer(value),
        Arg::TimeLeft => return out.time(value, "nsec"),
        Arg::MicroTime | Arg::MicroTimeOutput => return out.time(value, "usec"),
        Arg::Times => return out.file_times(value, "nsec"),
        Arg::MicroTimes => return out.file_times(value, "usec"),
        Arg::Timer | Arg::TimerOutput => return out.timer(value, "nsec"),
        Arg::MicroTimer | Arg::MicroTimerOutput => return out.timer(value, "usec"),
        Arg::Buffers => return out.buffers(value, args[index + 1] as usize, usize::MAX),
        Arg::BuffersOutput => return out.buffers(value, args[index + 1] as usize, result),
        Arg::Message => return out.message(value, None),
        Arg::MessageOutput => return out.message(value, Some(result)),
        Arg::Address => return out.address(value, args[index + 1] as usize),
        Arg::AddressOutput => {
            let len = out.value::<u32>(args[index + 1]).unwrap_or(0);
            return out.address(value, len as usize);
        }
        Arg::AddressLength | Arg::SocketValueLength => return out.numbers(value, 4),
        Arg::Position => return out.numbers(value, 8),
        Arg::GivenNumber => return out.numbers(value, 4),
        Arg::Numbers(size) => return out.numbers(value, size),
        Arg::UserOutput => return out.numbers(value, 4),
        Arg::User => user(value),
        Arg::Groups => return out.groups(value, args[0] as usize),
        Arg::GroupsOutput if args[0] == 0 => pointer(value),
        Arg::GroupsOutput => return out.groups(value, result),
        Arg::Pipe => return out.pipe(value),
        Arg::SignalNumber => print::signal(value),
        Arg::Action | Arg::ActionOutput => return out.action(value),
        Arg::Mask | Arg::MaskOutput => return out.mask(value),
        Arg::SignalInformation => return out.signal_information(value),
        Arg::SignalStack | Arg::SignalStackOutput => return out.signal_stack(value),
        // Without a child there is nothing.
        Arg::Status if result == 0 => pointer(value),
        Arg::Status => return out.status(value),
        Arg::Usage if call.name == "wait4" && result == 0 => pointer(value),
        Arg::Usage => return out.usage(value),
        Arg::Limit | Arg::LimitOutput => return out.limit(value),
        Arg::Polls => return out.polls(value, args[1] as usize, false),
        Arg::FileSet => return out.file_set(value, args[0] as usize),
        Arg::FileSetTime => return out.sized_mask(value),
        Arg::EpollEvent => return out.epoll_event(value),
        Arg::EpollEvents => return out.epoll_events(value, result),
        Arg::Entries => return out.entries(value, result),
        Arg::SystemName => return out.system_name(value),
        Arg::SystemInformation => return out.system_information(value),
        Arg::Futex => futex(value),
        Arg::FutexTime if matches!(args[1] & 0x7f, 3..=5) => value.to_string(),
        Arg::FutexTime => return out.time(value, "nsec"),
        Arg::Control => one(value, names::FCNTL, "F_???"),
        Arg::ControlArgument => return control_argument(out, args),
        Arg::DeviceRequest => device_request(value),
        Arg::DeviceArgument => return device_argument(out, args, outcome.is_some()),
        Arg::Process => one(value, names::PRCTL, "PR_???"),
        Arg::ProcessArgument(index) => return process_argument(out, index, args),
        Arg::SocketKind => socket_kind(value),
        Arg::SocketProtocol => match args[0] {
            2 | 10 => one(value, names::PROTOCOL, "IPPROTO_???"),
            16 => one(value, names::NETLINK, "NETLINK_???"),
            _ => value.to_string(),
        },
        Arg::SocketLevel => one(value, names::LEVEL, "SOL_???"),
        Arg::SocketOption => one(value, option_names(args[1]), "???"),
        Arg::SocketValue => {
            return out.socket_value((args[1], args[2]), value, args[4] as usize);
        }
        Arg::SocketValueOutput => {
            let len = out.value::<u32>(args[4]).unwrap_or(0);
            return out.socket_value((args[1], args[2]), value, len as usize);
        }
        Arg::CloneFlags => clone_start(args),
        Arg::CloneRest => return clone_end(out, args),
        Arg::Processors => return out.processors(value, args[1] as usize),
        Arg::ProcessorsOutput => return out.processors(value, result),
        Arg::Clock => one(value, names::CLOCK, "CLOCK_???"),
        Arg::TraceRequest => one(value, names::PTRACE, "PTRACE_???"),
        Arg::ReturnMask => {
            const PLACE: u64 = if cfg!(target_arch = "x86_64") {
                296
            } else {
                168
            };
            out.put("{mask=");
            out.mask(value.wrapping_add(PLACE));
            "}".into()
        }
        Arg::CloneArguments => return out.clone_arguments(value),
        Arg::Restarted => "<... resuming interrupted system call ...>".into(),
    };
    out.put(text);
}

/// Prints what a call has given.
pub fn print_result(out: &mut Printer, call: Option<&Call>, args: &Args, outcome: Outcome) {
    let value = outcome.value;
    if outcome.is_error {
        let text = match (names::error(-value), names::restart(-value)) {
            (Some((name, meaning)), _) => format!("-1 {name} ({meaning})"),
            (_, Some((name, meaning))) => format!("? {name} ({meaning})"),
            _ => format!("-1 (errno {})", -value),
        };
        out.put(text);
        return;
    }
    if call.is_some_and(|call| call.name == "prctl") && (args[0], value) == (3, 1) {
        out.put("1 (SUID_DUMP_USER)");
        return;
    }
    match call.map_or(Gives::Number, |call| call.gives) {
        Gives::Number | Gives::Time => out.put(value.to_string()),
        Gives::Address => out.put(number(value as u64)),
        Gives::File => out.file(value as i32),
        Gives::Mode => out.put(print::octal(value as u64)),
        Gives::Polls if value == 0 => out.put("0 (Timeout)"),
        Gives::Polls => {
            out.put(format!("{value} ("));
            out.polls(args[0], args[1] as usize, true);
            if call.is_some_and(|call| call.name == "ppoll") && args[2] != 0 {
                out.put(", left ");
                out.time(args[2], "nsec");
            }
            out.put(")");
        }
        Gives::Files if value == 0 => out.put("0 (Timeout)"),
        Gives::Files => {
            out.put(format!("{value} ("));
            let mut is_first = true;
            for (name, set) in ["in", "out", "except"].iter().zip(&args[1..4]) {
                let count = args[0] as usize;
                let mut own = Printer {
                    pid: out.pid,
                    style: out.style,
                    out: String::new(),
                };
                own.file_set(*set, count);
                if *set != 0 && own.out != "[]" {
                    out.put(if is_first { "" } else { ", " });
                    out.put(format!("{name} {}", own.out));
                    is_first = false;
                }
            }
            if args[4] != 0 {
                let is_micro = call.is_some_and(|call| call.name == "select");
                out.put(if is_first { "left " } else { ", left " });
                out.time(args[4], if is_micro { "usec" } else { "nsec" });
            }
            out.put(")");
        }
        Gives::Control => match args[1] {
            0 | 1030 => out.file(value as i32),
            1 if value != 0 => {
                let names = flags(value as u64, names::FD, "FD_???");
                out.put(format!("{value:#x} (flags {names})"));
            }
            3 => out.put(format!(
                "{} (flags {})",
                number(value as u64),
                open_flags(value as u64)
            )),
            1034 if value != 0 => {
                let names = flags(value as u64, names::SEALS, "F_SEAL_???");
                out.put(format!("{value:#x} (seals {names})"));
            }
            _ => out.put(value.to_string()),
        },
    }
}
