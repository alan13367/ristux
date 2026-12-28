//! The files in `/proc` about the whole system.

use alloc::{format, string::String};
use core::fmt::Write;

use super::{Content, FIRST_ENTRY, FsResult, Ino, ROOT, VfsError};
use crate::{
    arch::x86_64::{processor, speculation, tsc},
    config, process, sched, storage,
};

const NANOS_PER_TICK: u64 = 10_000_000;

pub struct Entry {
    pub name: &'static str,
    /// The path of the directory that it is in.
    parent: &'static str,
    pub content: Content,
}

impl Entry {
    const fn directory_in(parent: &'static str, name: &'static str) -> Self {
        Self {
            name,
            parent,
            content: Content::Directory,
        }
    }

    const fn text(parent: &'static str, name: &'static str, text: fn() -> String) -> Self {
        Self {
            name,
            parent,
            content: Content::Text(text),
        }
    }

    const fn setting(
        parent: &'static str,
        name: &'static str,
        text: fn() -> String,
        set: fn(&[u8]) -> FsResult<()>,
    ) -> Self {
        Self {
            name,
            parent,
            content: Content::Setting(text, set),
        }
    }

    /// The number of the directory that it is in.
    pub fn directory(&self) -> Ino {
        let (above, name) = self.parent.rsplit_once('/').unwrap_or(("", self.parent));
        let is_parent = |entry: &Self| entry.parent == above && entry.name == name;
        match ENTRIES.iter().position(is_parent) {
            Some(index) if !self.parent.is_empty() => FIRST_ENTRY + index as Ino,
            _ => ROOT,
        }
    }
}

pub const ENTRIES: &[Entry] = &[
    Entry {
        name: "mounts",
        parent: "",
        content: Content::Mounts,
    },
    Entry::text("", "cmdline", || {
        format!("{}\n", crate::boot_config::command_line().unwrap_or(""))
    }),
    Entry::text("", "cpuinfo", cpuinfo),
    Entry::text("", "crashes", process::crashes),
    Entry::text("", "devices.txt", crate::drivers::devices::list),
    Entry::text("", "filesystems", || {
        String::from(
            "nodev\tproc\nnodev\ttmpfs\nnodev\tdevtmpfs\nnodev\tsysfs\nnodev\tefivarfs\n\text2\n",
        )
    }),
    Entry::text("", "interrupts", crate::arch::x86_64::interrupts::describe),
    Entry::text("", "loadavg", loadavg),
    Entry::text("", "mapped", crate::storage::encrypted::describe),
    Entry::text("", "meminfo", meminfo),
    Entry::text("", "netinfo", crate::net::report::describe),
    Entry::text("", "partitions", partitions),
    Entry::text("", "stat", stat),
    Entry::text("", "swaps", || {
        String::from("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n")
    }),
    Entry::setting("", "sysrq-trigger", String::new, |command| match command {
        // To try what happens after an error of the kernel
        [b'c', ..] => panic!("somebody asked for it with /proc/sysrq-trigger"),
        _ => Err(VfsError::Invalid),
    }),
    Entry::text("", "uptime", uptime),
    Entry::text("", "vmstat", vmstat),
    Entry::text("", "version", || {
        format!(
            "{} version {} (ristux@ristux) {}\n",
            config::SYSTEM_NAME,
            config::RELEASE,
            config::VERSION
        )
    }),
    Entry::directory_in("", "bus"),
    Entry::directory_in("bus", "input"),
    Entry::text("bus/input", "devices", crate::drivers::input::describe),
    Entry::directory_in("", "net"),
    Entry::text("net", "arp", crate::net::report::neighbors),
    Entry::text("net", "dev", crate::net::report::interfaces),
    Entry::text("net", "firewall", crate::net::report::firewall),
    Entry::text("net", "pnp", crate::net::report::resolver),
    Entry::text("net", "route", crate::net::report::routes),
    Entry::text("net", "sockets", crate::net::report::sockets),
    Entry::text("net", "if_inet6", crate::net::report::v6_addresses),
    Entry::text("net", "ipv6_route", crate::net::report::v6_routes),
    Entry::text("net", "snmp", crate::net::counters::v4),
    Entry::text("net", "snmp6", crate::net::counters::v6),
    Entry::text("net", "unix", crate::net::report::unix),
    Entry::text("net", "tcp", || crate::net::report::tcp(false)),
    Entry::text("net", "tcp6", || crate::net::report::tcp(true)),
    Entry::text("net", "udp", || crate::net::report::udp(false)),
    Entry::text("net", "udp6", || crate::net::report::udp(true)),
    Entry::directory_in("", "sys"),
    Entry::directory_in("sys", "fs"),
    Entry::text("sys/fs", "file-max", || {
        String::from("9223372036854775807\n")
    }),
    Entry::text("sys/fs", "nr_open", || format!("{}\n", process::MAX_FDS)),
    Entry::text("sys/fs", "pipe-max-size", || String::from("1048576\n")),
    Entry::directory_in("sys/fs", "inotify"),
    Entry::text("sys/fs/inotify", "max_queued_events", || {
        String::from("16384\n")
    }),
    Entry::text("sys/fs/inotify", "max_user_instances", || {
        String::from("1024\n")
    }),
    Entry::text("sys/fs/inotify", "max_user_watches", || {
        String::from("1048576\n")
    }),
    Entry::directory_in("sys", "kernel"),
    Entry::text("sys/kernel", "cap_last_cap", || String::from("40\n")),
    Entry::setting(
        "sys/kernel",
        "hostname",
        || format!("{}\n", crate::syscall::linux::host_name()),
        |name| crate::syscall::linux::set_host_name(name).map_err(|_| VfsError::Invalid),
    ),
    Entry::text("sys/kernel", "osrelease", || {
        format!("{}\n", config::RELEASE)
    }),
    Entry::text("sys/kernel", "ostype", || {
        format!("{}\n", config::SYSTEM_NAME)
    }),
    Entry::text("sys/kernel", "pid_max", || String::from("4194304\n")),
    // Whom files belong to whose owner has no number here.
    Entry::text("sys/kernel", "overflowuid", || String::from("65534\n")),
    Entry::text("sys/kernel", "overflowgid", || String::from("65534\n")),
    Entry::text("sys/kernel", "version", || format!("{}\n", config::VERSION)),
    Entry::directory_in("sys/kernel", "random"),
    Entry::text("sys/kernel/random", "boot_id", || {
        static ID: crate::sync::spinlock::SpinLock<Option<u128>> =
            crate::sync::spinlock::SpinLock::new(None);
        let new = random_number();
        format!("{}\n", unique_name(*ID.lock().get_or_insert(new)))
    }),
    Entry::text("sys/kernel/random", "entropy_avail", || {
        String::from("256\n")
    }),
    Entry::text("sys/kernel/random", "uuid", || {
        format!("{}\n", unique_name(random_number()))
    }),
    Entry::directory_in("sys", "net"),
    Entry::directory_in("sys/net", "core"),
    Entry::text("sys/net/core", "somaxconn", || String::from("4096\n")),
    Entry::directory_in("sys/net", "ipv4"),
    Entry::text("sys/net/ipv4", "ip_forward", || String::from("0\n")),
    Entry::directory_in("sys", "vm"),
    // Programs may ask for more memory than there is.
    Entry::text("sys/vm", "overcommit_memory", || String::from("0\n")),
    Entry::text("sys/vm", "swappiness", || String::from("0\n")),
];

fn random_number() -> u128 {
    let mut bytes = [0; 16];
    crate::entropy::fill_random(&mut bytes);
    u128::from_be_bytes(bytes)
}

/// A random number in the form of a UUID of version 4.
fn unique_name(number: u128) -> String {
    let number = number & !(0xf << 76) & !(0b11 << 62) | 4 << 76 | 0b10 << 62;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        number >> 96,
        number >> 80 & 0xffff,
        number >> 64 & 0xffff,
        number >> 48 & 0xffff,
        number & 0xffff_ffff_ffff
    )
}

fn cpuinfo() -> String {
    let processor = processor::describe();
    let count = sched::cpu_count();
    let megahertz = tsc::hz().unwrap_or(0) / 1000;
    let megahertz = format!("{}.{:03}", megahertz / 1000, megahertz % 1000);
    let mut text = String::new();
    for index in 0..count {
        let _ = write!(
            text,
            "processor\t: {index}\n\
             vendor_id\t: {}\n\
             cpu family\t: {}\n\
             model\t\t: {}\n\
             model name\t: {}\n\
             stepping\t: {}\n\
             cpu MHz\t\t: {megahertz}\n\
             physical id\t: 0\n\
             siblings\t: {count}\n\
             core id\t\t: {index}\n\
             cpu cores\t: {count}\n\
             apicid\t\t: {index}\n\
             fpu\t\t: yes\n\
             fpu_exception\t: yes\n\
             cpuid level\t: {}\n\
             wp\t\t: yes\n\
             flags\t\t: {}\n\
             bugs\t\t: {}\n\
             bogomips\t: {megahertz}\n\
             clflush size\t: {}\n\
             address sizes\t: {} bits physical, {} bits virtual\n\n",
            processor.vendor,
            processor.family,
            processor.model,
            processor.name,
            processor.stepping,
            processor.highest_leaf,
            processor.features,
            speculation::flaw_names(),
            processor.cache_line,
            processor.physical_bits,
            processor.virtual_bits,
        );
    }
    text
}

fn loadavg() -> String {
    let [short, medium, long] =
        sched::loads().map(|load| format!("{}.{:02}", load / 100, load % 100));
    let threads = process::stats().thread_count;
    let last = process::last_id();
    let running = sched::running();
    format!("{short} {medium} {long} {running}/{threads} {last}\n")
}

fn meminfo() -> String {
    let stats = crate::memory::stats();
    let kib = |pages: usize| pages * 4;
    // Files in memory make room when somebody needs it.
    let available = stats.frames.free_frames + stats.cache.pages - stats.cache.dirty;
    let heap = stats.heap.used_bytes / 1024;
    let mut text = String::new();
    for (name, value) in [
        ("MemTotal", kib(stats.frames.total_frames)),
        ("MemFree", kib(stats.frames.free_frames)),
        ("MemAvailable", kib(available)),
        ("Buffers", 0),
        ("Cached", kib(stats.cache.pages)),
        ("SwapCached", 0),
        ("SwapTotal", 0),
        ("SwapFree", 0),
        ("Dirty", kib(stats.cache.dirty)),
        ("Writeback", kib(crate::fs::waiting_pages())),
        ("Shmem", 0),
        ("Slab", heap),
        ("SReclaimable", 0),
        ("SUnreclaim", heap),
        ("HeapUsed", heap),
        ("HeapFree", stats.heap.free_bytes / 1024),
    ] {
        let _ = writeln!(text, "{:<15} {value:>8} kB", format!("{name}:"));
    }
    text
}

fn partitions() -> String {
    let mut text = String::from("major minor  #blocks  name\n\n");
    for (name, device) in storage::block::devices() {
        let (major, minor) = device.number();
        let _ = writeln!(
            text,
            "{major:4} {minor:8} {:10} {name}",
            device.sector_count / 2
        );
    }
    text
}

fn vmstat() -> String {
    let memory = crate::memory::stats();
    let (read, written) = storage::block::moved_sectors();
    format!(
        "nr_free_pages {}\npgpgin {}\npgpgout {}\npswpin 0\npswpout 0\n",
        memory.frames.free_frames,
        read / 2,
        written / 2
    )
}

fn stat() -> String {
    let uptime = crate::time::uptime_nanos();
    let ticks = |nanos: u64| nanos / NANOS_PER_TICK;
    let mut lines = String::new();
    let (mut user, mut system, mut idle, mut switches) = (0, 0, 0, 0);
    for cpu in sched::cpu_use() {
        let own_idle = uptime.saturating_sub(cpu.busy);
        let own_user = cpu.busy.saturating_sub(cpu.system);
        user += own_user;
        system += cpu.system;
        idle += own_idle;
        switches += cpu.switches;
        let (own_user, own_idle) = (ticks(own_user), ticks(own_idle));
        let own_system = ticks(cpu.system);
        let _ = writeln!(
            lines,
            "cpu{} {own_user} 0 {own_system} {own_idle} 0 0 0 0 0 0",
            cpu.index
        );
    }
    let started = crate::time::now_nanos().saturating_sub(uptime) / 1_000_000_000;
    format!(
        "cpu  {} 0 {} {} 0 0 0 0 0 0\n{lines}intr {}\nctxt {switches}\nbtime {started}\n\
         processes {}\nprocs_running {}\nprocs_blocked 0\n",
        ticks(user),
        ticks(system),
        ticks(idle),
        crate::arch::x86_64::interrupts::count(),
        process::last_id(),
        sched::running()
    )
}

fn uptime() -> String {
    let uptime = crate::time::uptime_nanos();
    let idle: u64 = sched::cpu_use()
        .map(|cpu| uptime.saturating_sub(cpu.busy))
        .sum();
    let shown = |nanos: u64| {
        let hundredths = nanos / NANOS_PER_TICK;
        format!("{}.{:02}", hundredths / 100, hundredths % 100)
    };
    format!("{} {}\n", shown(uptime), shown(idle))
}
