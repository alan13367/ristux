//! Checks `/dev/dri/renderD128`: work on all engines, memory of programs, waiting, sharing, and what
//! happens when work never ends.
//!
//! `gpu_check speed` measures how long it takes to hand in work, and to hear about its end.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, vec::Vec};
use core::ptr;

use ristux_userland::{
    checks::{Checks, print, sleep, status_of},
    sys,
};

const O_RDWR: i32 = 2;
const O_CLOEXEC: u32 = 0o2000000;
const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_SHARED: i32 = 1;
const MAP_PRIVATE_ANONYMOUS: i32 = 0x22;
const PAGE: usize = 4096;

const ENOENT: isize = -2;
const EFAULT: isize = -14;
const EINVAL: isize = -22;
const ENODEV: isize = -19;
const ENOMEM: isize = -12;
const ETIME: isize = -62;
const ECANCELED: isize = -125;

const VERSION: usize = 0xc040_6400;
const CLOSE: usize = 0x4008_6409;
const GIVE_BUFFER: usize = 0xc00c_642d;
const TAKE_BUFFER: usize = 0xc00c_642e;
const ADD_FRAMEBUFFER: usize = 0xc068_64b8;
const QUERY: usize = 0xc028_6440;
const CREATE_BUFFER: usize = 0xc038_6441;
const MAP_OFFSET: usize = 0xc028_6442;
const CREATE_VM: usize = 0xc020_6443;
const DESTROY_VM: usize = 0x4018_6444;
const BIND: usize = 0x4088_6445;
const CREATE_QUEUE: usize = 0xc030_6446;
const DESTROY_QUEUE: usize = 0x4018_6447;
const GET_QUEUE: usize = 0xc028_6448;
const RUN: usize = 0x4038_6449;
const WAIT_VALUE: usize = 0xc048_644a;
const CREATE_OBJECT: usize = 0xc008_64bf;
const DESTROY_OBJECT: usize = 0xc008_64c0;
const GIVE_OBJECT: usize = 0xc018_64c1;
const TAKE_OBJECT: usize = 0xc018_64c2;
const WAIT: usize = 0xc028_64c3;
const RESET: usize = 0xc010_64c4;
const SIGNAL: usize = 0xc010_64c5;
const WAIT_POINTS: usize = 0xc030_64ca;
const QUERY_POINTS: usize = 0xc018_64cb;
const SIGNAL_POINTS: usize = 0xc018_64cd;
const EXPORT_MOMENT: usize = 0xc008_6202;
const IMPORT_MOMENT: usize = 0x4008_6203;
const MOMENT_FACTS: usize = 0xc038_3e04;

const ENGINES: [&str; 4] = ["render", "copy", "video", "video-enhance"];
const NANOS: u64 = 1_000_000_000;

type Words<const N: usize> = [u32; N];

fn ask<const N: usize>(fd: i32, request: usize, words: &mut Words<N>) -> isize {
    sys::ioctl(fd, request, words.as_mut_ptr() as usize)
}

fn halves(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

fn address<T>(value: &T) -> [u32; 2] {
    halves(ptr::from_ref(value) as u64)
}

fn now() -> u64 {
    let mut time = sys::Timespec::default();
    let _ = sys::clock_gettime(1, &raw mut time);
    time.tv_sec as u64 * NANOS + time.tv_nsec as u64
}

fn open() -> i32 {
    sys::open(c"/dev/dri/renderD128".as_ptr().cast(), O_RDWR, 0) as i32
}

/// Something that gives a number, or an error below zero.
fn named<const N: usize>(result: isize, words: &Words<N>, at: usize) -> Result<u32, isize> {
    if result == 0 {
        Ok(words[at])
    } else {
        Err(result)
    }
}

fn create_buffer(fd: i32, len: usize, flags: u32, caching: u32) -> Result<u32, isize> {
    let [low, high] = halves(len as u64);
    let mut words: Words<14> = [0, 0, low, high, 1, flags, 0, 0, caching, 0, 0, 0, 0, 0];
    let result = ask(fd, CREATE_BUFFER, &mut words);
    named(result, &words, 7)
}

fn create_vm(fd: i32, flags: u32) -> Result<u32, isize> {
    let mut words: Words<8> = [0, 0, flags, 0, 0, 0, 0, 0];
    let result = ask(fd, CREATE_VM, &mut words);
    named(result, &words, 3)
}

fn create_queue(fd: i32, vm: u32, class: u32, priority: u32) -> Result<u32, isize> {
    let place: Words<2> = [class, 0];
    let mut extension: Words<12> = [0; 12];
    extension[6] = priority;
    let [low, high] = address(&extension);
    let [place_low, place_high] = address(&place);
    let mut words: Words<12> = [
        low,
        high,
        1 | 1 << 16,
        vm,
        0,
        0,
        place_low,
        place_high,
        0,
        0,
        0,
        0,
    ];
    let result = ask(fd, CREATE_QUEUE, &mut words);
    named(result, &words, 5)
}

fn create_object(fd: i32) -> u32 {
    let mut words: Words<2> = [0, 0];
    ask(fd, CREATE_OBJECT, &mut words);
    words[0]
}

/// Something to wait for, or to tell: an object, and a point of it or 0.
#[derive(Clone, Copy)]
struct Sync {
    object: u32,
    point: u64,
    tells: bool,
}

impl Sync {
    fn words(self) -> Words<12> {
        let [low, high] = halves(self.point);
        let kind = (self.point != 0).into();
        [
            0,
            0,
            kind,
            self.tells.into(),
            self.object,
            0,
            low,
            high,
            0,
            0,
            0,
            0,
        ]
    }
}

fn run(fd: i32, queue: u32, batch: u64, syncs: &[Sync]) -> isize {
    let list: Vec<Words<12>> = syncs.iter().map(|sync| sync.words()).collect();
    let [low, high] = halves(list.as_ptr() as u64);
    let [batch_low, batch_high] = halves(batch);
    let count = (batch != 0).into();
    let mut words: Words<14> = [
        0,
        0,
        queue,
        list.len() as u32,
        low,
        high,
        batch_low,
        batch_high,
        count,
        0,
        0,
        0,
        0,
        0,
    ];
    ask(fd, RUN, &mut words)
}

/// One change of addresses.
#[derive(Clone, Copy, Default)]
struct Change {
    buffer: u32,
    kind: u32,
    offset: u64,
    len: u64,
    start: u64,
    what: u32,
    flags: u32,
}

fn bind(fd: i32, vm: u32, change: Change, syncs: &[Sync]) -> isize {
    let list: Vec<Words<12>> = syncs.iter().map(|sync| sync.words()).collect();
    let mut words: Words<34> = [0; 34];
    words[2] = vm;
    words[5] = 1;
    words[8] = change.buffer;
    words[9] = change.kind;
    [words[10], words[11]] = halves(change.offset);
    [words[12], words[13]] = halves(change.len);
    [words[14], words[15]] = halves(change.start);
    words[16] = change.what;
    words[17] = change.flags;
    words[27] = list.len() as u32;
    [words[28], words[29]] = halves(list.as_ptr() as u64);
    ask(fd, BIND, &mut words)
}

/// Waits so many milliseconds at most.
fn wait_for(fd: i32, object: u32, point: u64, limit_ms: u64) -> isize {
    let [low, high] = halves(now() + limit_ms * 1_000_000);
    if point == 0 {
        let [names_low, names_high] = address(&object);
        let mut words: Words<10> = [names_low, names_high, low, high, 1, 0, 0, 0, 0, 0];
        return ask(fd, WAIT, &mut words);
    }
    let [names_low, names_high] = address(&object);
    let [points_low, points_high] = address(&point);
    let mut words: Words<12> = [
        names_low,
        names_high,
        points_low,
        points_high,
        low,
        high,
        1,
        0,
        0,
        0,
        0,
        0,
    ];
    ask(fd, WAIT_POINTS, &mut words)
}

/// A buffer that the program can see, and that engines find at an address.
struct Memory {
    name: u32,
    place: usize,
    start: u64,
}

impl Memory {
    fn new(fd: i32, vm: u32, len: usize, start: u64) -> Option<Self> {
        let name = create_buffer(fd, len, 0, 1).ok()?;
        let place = map(fd, name, len)?;
        let change = Change {
            buffer: name,
            len: len as u64,
            start,
            ..Change::default()
        };
        (bind(fd, vm, change, &[]) == 0).then_some(Self { name, place, start })
    }

    fn get(&self, index: usize) -> u32 {
        // SAFETY: only small numbers are used, which are inside.
        unsafe { ptr::read_volatile((self.place as *const u32).add(index)) }
    }

    fn put(&self, index: usize, values: &[u32]) {
        for (offset, value) in values.iter().enumerate() {
            // SAFETY: as in `get`.
            unsafe { ptr::write_volatile((self.place as *mut u32).add(index + offset), *value) };
        }
    }
}

fn map(fd: i32, name: u32, len: usize) -> Option<usize> {
    let mut words: Words<10> = [0; 10];
    words[2] = name;
    if ask(fd, MAP_OFFSET, &mut words) != 0 {
        return None;
    }
    let offset = words[4] as usize | (words[5] as usize) << 32;
    let place = sys::mmap(0, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, offset);
    usize::try_from(place).ok()
}

const END: u32 = 0xa << 23;

/// The commands that write a number to an address.
fn store(address: u64, value: u32) -> [u32; 5] {
    let [low, high] = halves(address);
    [0x20 << 23 | 2, low, high, value, END]
}

/// The commands that wait until there is a number at an address, for ever if need be.
fn hold(address: u64, value: u32) -> [u32; 5] {
    let [low, high] = halves(address);
    // It looks again and again whether both are the same.
    [0x1c << 23 | 1 << 15 | 4 << 12 | 2, value, low, high, END]
}

/// The commands that go on for ever, without a place to stop.
fn turn_for_ever(start: u64) -> [u32; 4] {
    let [low, high] = halves(start);
    [0x31 << 23 | 1 << 8 | 1, low, high, END]
}

const CODE: u64 = 0x10_0000;
const DATA: u64 = 0x7f_0000_0000;
const HIGH: u64 = 0xffff_0000_0000;

/// Everything that is needed to run something.
struct Setting {
    fd: i32,
    vm: u32,
    code: Memory,
    data: Memory,
}

impl Setting {
    fn new() -> Option<Self> {
        let fd = open();
        let vm = create_vm(fd, 0).ok()?;
        let code = Memory::new(fd, vm, 4 * PAGE, CODE)?;
        let data = Memory::new(fd, vm, 4 * PAGE, DATA)?;
        Some(Self { fd, vm, code, data })
    }

    /// Runs what is at an address in a new queue, and gives an object that tells about its end.
    fn begin(&self, class: u32, start: u64) -> Result<(u32, u32), isize> {
        let queue = create_queue(self.fd, self.vm, class, 1)?;
        let object = create_object(self.fd);
        let tell = Sync {
            object,
            point: 0,
            tells: true,
        };
        match run(self.fd, queue, start, &[tell]) {
            0 => Ok((queue, object)),
            error => Err(error),
        }
    }

    /// Runs something in a new queue, and waits for it.
    fn try_out(&self, class: u32, commands: &[u32], limit_ms: u64) -> (isize, u32) {
        self.code.put(0, commands);
        match self.begin(class, CODE) {
            Ok((queue, object)) => (wait_for(self.fd, object, 0, limit_ms), queue),
            Err(error) => (error, 0),
        }
    }

    fn is_broken(&self, queue: u32) -> bool {
        let mut words: Words<10> = [0; 10];
        words[2] = queue;
        ask(self.fd, GET_QUEUE, &mut words) == 0 && words[4] == 1
    }
}

impl Drop for Setting {
    fn drop(&mut self) {
        let _ = sys::munmap(self.code.place, 4 * PAGE);
        let _ = sys::munmap(self.data.place, 4 * PAGE);
        let _ = sys::close(self.fd);
    }
}

fn check_work(checks: &mut Checks, it: &Setting) {
    for (class, name) in ENGINES.iter().enumerate() {
        let value = 0x1234_0000 + class as u32;
        let commands = store(DATA + 64 * class as u64, value);
        let (result, _) = it.try_out(class as u32, &commands, 2000);
        checks.that(
            &format!("{name} writes a number"),
            result == 0 && it.data.get(16 * class) == value,
        );
    }
    // Mesa writes such addresses with the highest bit in all above it.
    let high = Memory::new(it.fd, it.vm, PAGE, HIGH);
    checks.that(
        "commands can be in the upper half",
        high.is_some_and(|high| {
            high.put(0, &store(DATA + 8, 78));
            it.begin(0, HIGH | 0xffff << 48)
                .is_ok_and(|(_, object)| wait_for(it.fd, object, 0, 2000) == 0)
                && it.data.get(2) == 78
        }),
    );
    // The memory of others is somewhere else, also at the same address.
    let other = Setting::new();
    checks.that(
        "another program sees nothing of it",
        other.is_some_and(|other| {
            let commands = store(DATA + 4, 77);
            other.try_out(0, &commands, 2000).0 == 0
                && other.data.get(0) == 0
                && other.data.get(1) == 77
                && it.data.get(1) == 0
        }),
    );
}

fn check_waiting(checks: &mut Checks, it: &Setting) {
    let fd = it.fd;
    let queues: Vec<u32> = (0..4)
        .filter_map(|class| create_queue(fd, it.vm, class, 1).ok())
        .collect();
    let [render, copy, ..] = queues[..] else {
        checks.that("there are queues", false);
        return;
    };
    let line = create_object(fd);
    let last = create_object(fd);
    it.data.put(100, &[0, 0, 0]);
    it.code.put(0, &hold(DATA + 400, 1));
    it.code.put(16, &store(DATA + 404, 5));
    let point = |object, point, tells| Sync {
        object,
        point,
        tells,
    };
    let first = run(fd, render, CODE, &[point(line, 7, true)]);
    let waits = point(line, 7, false);
    let second = run(fd, copy, CODE + 64, &[waits, point(last, 0, true)]);
    checks.that("work can wait for other work", first == 0 && second == 0);
    checks.that(
        "nothing begins too early",
        wait_for(fd, last, 0, 50) == ETIME && it.data.get(101) == 0,
    );
    it.data.put(100, &[1]);
    checks.that(
        "it goes on afterwards",
        wait_for(fd, last, 0, 2000) == 0 && it.data.get(101) == 5,
    );
    checks.that("the point is done", wait_for(fd, line, 7, 0) == 0);
    let mut words: Words<6> = [0; 6];
    let mut number = 0u64;
    [words[0], words[1]] = address(&line);
    [words[2], words[3]] = halves((&raw mut number) as u64);
    words[4] = 1;
    checks.that(
        "a program can ask how far it is",
        ask(fd, QUERY_POINTS, &mut words) == 0 && number == 7,
    );
    checks.that(
        "nobody has said what a later point is",
        wait_for(fd, line, 8, 10) == EINVAL,
    );
    let next = 9u64;
    [words[2], words[3]] = address(&next);
    checks.that(
        "a program can finish points itself",
        ask(fd, SIGNAL_POINTS, &mut words) == 0 && wait_for(fd, line, 9, 0) == 0,
    );
    let mut words: Words<4> = [0, 0, 1, 0];
    [words[0], words[1]] = address(&last);
    checks.that(
        "an object can begin again",
        ask(fd, RESET, &mut words) == 0
            && wait_for(fd, last, 0, 0) == EINVAL
            && ask(fd, SIGNAL, &mut words) == 0
            && wait_for(fd, last, 0, 0) == 0,
    );
    // Without commands: news about everything before
    it.code.put(0, &store(DATA + 408, 6));
    let result = run(fd, render, CODE, &[]);
    let news = run(fd, render, 0, &[point(last, 0, true)]);
    checks.that(
        "a queue says when it has done everything",
        result == 0 && news == 0 && wait_for(fd, last, 0, 2000) == 0 && it.data.get(102) == 6,
    );
}

/// Whoever is more urgent goes first, also if somebody else has begun.
fn check_urgent(checks: &mut Checks, it: &Setting) {
    let fd = it.fd;
    let (Ok(slow), Ok(fast)) = (create_queue(fd, it.vm, 0, 0), create_queue(fd, it.vm, 0, 2))
    else {
        checks.that("there are queues with priorities", false);
        return;
    };
    let [slow_end, fast_end] = [create_object(fd), create_object(fd)];
    let tells = |object| {
        [Sync {
            object,
            point: 0,
            tells: true,
        }]
    };
    it.data.put(120, &[0, 0]);
    it.code.put(0, &hold(DATA + 480, 1));
    it.code.put(16, &store(DATA + 484, 9));
    run(fd, slow, CODE, &tells(slow_end));
    let _ = sleep(5);
    let start = now();
    run(fd, fast, CODE + 64, &tells(fast_end));
    let result = wait_for(fd, fast_end, 0, 1000);
    let passed = (now() - start) / 1000;
    checks.that(
        &format!("urgent work does not wait for other work ({passed} us)"),
        result == 0 && it.data.get(121) == 9 && wait_for(fd, slow_end, 0, 0) == ETIME,
    );
    it.data.put(120, &[1]);
    checks.that(
        "the other work goes on afterwards",
        wait_for(fd, slow_end, 0, 2000) == 0,
    );
}

fn check_hangs(checks: &mut Checks, it: &Setting) {
    let other = Setting::new();
    // All at the same time, because each takes some seconds
    it.code.put(0, &turn_for_ever(CODE));
    let start = now();
    let begun = [0, 1, 2, 3].map(|class| it.begin(class, CODE));
    for (class, name) in ENGINES.iter().enumerate() {
        let (queue, object) = begun[class].unwrap_or_default();
        let result = wait_for(it.fd, object, 0, 12_000);
        let passed = (now() - start) / 1_000_000;
        checks.that(
            &format!("{name} is stopped when work never ends ({passed} ms)"),
            result == 0 && it.is_broken(queue),
        );
        checks.that(
            "its queue takes nothing more",
            run(it.fd, queue, CODE, &[]) == ECANCELED,
        );
        checks.that(
            "others go on as if nothing had happened",
            other.as_ref().is_some_and(|other| {
                let commands = store(DATA + 8, 1000 + class as u32);
                other.try_out(class as u32, &commands, 2000).0 == 0
                    && other.data.get(2) == 1000 + class as u32
            }),
        );
    }
    // An address where nothing is
    let (result, queue) = it.try_out(0, &store(0x5000_0000, 1), 12_000);
    let is_kept = it.data.get(0) == 0x1234_0000;
    checks.that(
        &format!(
            "nothing breaks at an address where nothing is (stopped: {})",
            it.is_broken(queue)
        ),
        result == 0 && is_kept,
    );
    checks.that(
        "the engine works afterwards",
        other.is_some_and(|other| {
            other.try_out(0, &store(DATA + 12, 3), 2000).0 == 0 && other.data.get(3) == 3
        }),
    );
}

fn check_memory(checks: &mut Checks, it: &Setting) {
    let fd = it.fd;
    // The memory of the program itself
    let flags = MAP_PRIVATE_ANONYMOUS;
    let own = sys::mmap(0, PAGE, PROT_READ | PROT_WRITE, flags, -1, 0) as usize;
    let change = Change {
        offset: own as u64,
        len: PAGE as u64,
        start: 0x20_0000,
        what: 2,
        ..Change::default()
    };
    checks.that("engines can use memory of a program", {
        bind(fd, it.vm, change, &[]) == 0
            && it.try_out(0, &store(0x20_0010, 21), 2000).0 == 0
            // SAFETY: the page is there.
            && unsafe { ptr::read_volatile((own + 16) as *const u32) } == 21
    });
    let missing = Change {
        offset: 0x1000,
        ..change
    };
    checks.that(
        "but none that is not there",
        bind(fd, it.vm, missing, &[]) == EFAULT,
    );

    // Something else at the same address
    let Some(second) = Memory::new(fd, it.vm, PAGE, 0x20_0000) else {
        checks.that("other memory takes the place", false);
        return;
    };
    checks.that("other memory takes the place", {
        it.try_out(1, &store(second.start + 16, 22), 2000).0 == 0
            && second.get(4) == 22
            // SAFETY: as above.
            && unsafe { ptr::read_volatile((own + 16) as *const u32) } == 21
    });
    let zeros = Change {
        len: PAGE as u64,
        start: 0x20_0000,
        flags: 4,
        ..Change::default()
    };
    checks.that("writes to nowhere are forgotten", {
        bind(fd, it.vm, zeros, &[]) == 0
            && it.try_out(0, &store(0x20_0010, 23), 2000).0 == 0
            && second.get(4) == 22
    });

    // A second way to the same memory, only for reading
    let again = Change {
        buffer: it.data.name,
        len: PAGE as u64,
        start: 0x30_0000,
        flags: 1,
        ..Change::default()
    };
    let before = it.data.get(8);
    let result = bind(fd, it.vm, again, &[]);
    it.try_out(1, &store(0x30_0020, 24), 12_000);
    checks.that("no engine writes to memory that is only for reading", {
        result == 0 && it.data.get(8) == before
    });
    let (result, _) = it.try_out(1, &store(DATA + 32, before), 5000);
    checks.that(
        "the engine works afterwards, if need be after a reset",
        result == 0,
    );

    // Around the caches, as for the screen
    let picture = create_buffer(fd, 16 * PAGE, 2, 2).ok();
    let place = picture.and_then(|name| map(fd, name, 16 * PAGE));
    checks.that("a buffer for the screen is empty and can be written", {
        picture.zip(place).is_some_and(|(name, place)| {
            let change = Change {
                buffer: name,
                kind: 1,
                len: 16 * PAGE as u64,
                start: 0x40_0000,
                ..Change::default()
            };
            let read = |at: usize| {
                // SAFETY: the buffer is longer than that.
                unsafe { ptr::read_volatile((place + at) as *const u32) }
            };
            read(0x5000) == 0
                && bind(fd, it.vm, change, &[]) == 0
                && it.try_out(1, &store(0x40_5000, 25), 2000).0 == 0
                && read(0x5000) == 25
        })
    });
}

/// Changes of addresses that have to wait until engines do not need the old ones any more.
fn check_changes(checks: &mut Checks) {
    const PLACE: u64 = 0x50_0000;
    let Some(it) = Setting::new() else {
        checks.that("there is another program", false);
        return;
    };
    let fd = it.fd;
    // The first or the second part of the same buffer
    let change = |part: u64| Change {
        buffer: it.data.name,
        offset: part * PAGE as u64,
        len: PAGE as u64,
        start: PLACE,
        ..Change::default()
    };
    let queues: Vec<u32> = (0..4)
        .filter_map(|class| create_queue(fd, it.vm, class, 1).ok())
        .collect();
    let [render, ..] = queues[..] else {
        checks.that("there are queues", false);
        return;
    };
    let sync = |object, tells| Sync {
        object,
        point: 0,
        tells,
    };
    let write_all = |first: u32, waits: &[Sync]| -> Vec<u32> {
        let run = |(class, queue): (usize, &u32)| {
            let commands = store(PLACE + 64 * class as u64, first + class as u32);
            it.code.put(16 * (class + 1), &commands);
            let end = create_object(fd);
            let mut syncs = waits.to_vec();
            syncs.push(sync(end, true));
            run(fd, *queue, CODE + 64 * (class as u64 + 1), &syncs);
            end
        };
        queues.iter().enumerate().map(run).collect()
    };
    let are_there = |part: usize, first: u32| {
        (0..4).all(|class| it.data.get(part * PAGE / 4 + 16 * class) == first + class as u32)
    };
    let is_bound = bind(fd, it.vm, change(0), &[]) == 0;
    let ends = write_all(50, &[]);
    checks.that("all engines find an address", {
        is_bound && ends.iter().all(|end| wait_for(fd, *end, 0, 2000) == 0) && are_there(0, 50)
    });

    let changed = create_object(fd);
    it.data.put(200, &[0]);
    it.code.put(0, &hold(DATA + 800, 1));
    let held = run(fd, render, CODE, &[]);
    let result = bind(fd, it.vm, change(1), &[sync(changed, true)]);
    // This work waits for the change, which must not wait for this work.
    let ends = write_all(60, &[sync(changed, false)]);
    checks.that("addresses stay while they are needed", {
        held == 0 && result == 0 && wait_for(fd, changed, 0, 30) == ETIME
    });
    it.data.put(200, &[1]);
    checks.that("they change afterwards", wait_for(fd, changed, 0, 2000) == 0);
    checks.that("and work that has waited for that goes on", {
        ends.iter().all(|end| wait_for(fd, *end, 0, 2000) == 0)
    });
    checks.that("all engines have forgotten the old memory", {
        are_there(1, 60) && are_there(0, 50)
    });

    // The addresses of a program can go away before a change of them.
    let [holds, never] = [create_object(fd), create_object(fd)];
    it.data.put(200, &[0]);
    run(fd, render, CODE, &[sync(holds, true)]);
    let vm = create_vm(fd, 0).unwrap_or(0);
    let result = bind(fd, vm, change(0), &[sync(holds, false), sync(never, true)]);
    let is_early = wait_for(fd, never, 0, 0) == ETIME;
    let mut words: Words<6> = [0; 6];
    words[0] = vm;
    let is_gone = ask(fd, DESTROY_VM, &mut words) == 0;
    checks.that("nobody waits for ever for a change that does not come", {
        result == 0 && is_early && is_gone && wait_for(fd, never, 0, 1000) == 0
    });
    it.data.put(200, &[1]);
}

fn check_sharing(checks: &mut Checks, it: &Setting) {
    let mut words: Words<3> = [it.data.name, O_CLOEXEC | O_RDWR as u32, 0];
    let given = ask(it.fd, GIVE_BUFFER, &mut words);
    let file = words[2] as i32;
    checks.that("a buffer can go to others", given == 0);
    checks.that(
        "the file knows its size",
        sys::lseek(file, 0, 2) == 4 * PAGE as isize,
    );
    let Some(other) = Setting::new() else {
        checks.that("there is another program", false);
        return;
    };
    let mut words: Words<3> = [0, 0, file as u32];
    let taken = ask(other.fd, TAKE_BUFFER, &mut words);
    let name = words[0];
    let again = ask(other.fd, TAKE_BUFFER, &mut words);
    checks.that(
        "somebody else has it, and it keeps its name",
        taken == 0 && again == 0 && words[0] == name,
    );
    let change = Change {
        buffer: name,
        len: PAGE as u64,
        start: 0x20_0000,
        ..Change::default()
    };
    checks.that("engines write to it for somebody else", {
        bind(other.fd, other.vm, change, &[]) == 0
            && other.try_out(0, &store(0x20_0100, 31), 2000).0 == 0
            && it.data.get(64) == 31
    });
    let screen = sys::open(c"/dev/dri/card0".as_ptr().cast(), O_RDWR, 0) as i32;
    let mut words: Words<3> = [0, 0, file as u32];
    let taken = ask(screen, TAKE_BUFFER, &mut words);
    let name = words[0];
    let again = ask(screen, TAKE_BUFFER, &mut words);
    checks.that(
        "the screen takes it, and it keeps its name",
        taken == 0 && again == 0 && name != 0 && words[0] == name,
    );
    let mut picture: Words<26> = [0; 26];
    picture[1..4].copy_from_slice(&[64, 64, u32::from_le_bytes(*b"XR24")]);
    (picture[5], picture[9]) = (name, 256);
    checks.is(
        "it can be a picture",
        ask(screen, ADD_FRAMEBUFFER, &mut picture),
        0,
    );
    picture[2] = 65;
    checks.is(
        "but not a larger one",
        ask(screen, ADD_FRAMEBUFFER, &mut picture),
        EINVAL,
    );
    let mut words: Words<3> = [0, 0, screen as u32];
    checks.is(
        "the screen takes nothing else",
        ask(screen, TAKE_BUFFER, &mut words),
        EINVAL,
    );
    let _ = sys::close(screen);
    let place = sys::mmap(0, PAGE, PROT_READ, MAP_SHARED, file, 0);
    checks.that("a program can look into the file", {
        // SAFETY: the page is there if there was no error.
        place > 0 && unsafe { ptr::read_volatile((place as usize + 256) as *const u32) } == 31
    });

    // News about work goes with the buffer, and to objects of others.
    let object = create_object(it.fd);
    let queue = create_queue(it.fd, it.vm, 0, 1).unwrap_or(0);
    it.data.put(200, &[0]);
    it.code.put(0, &hold(DATA + 800, 1));
    let tell = Sync {
        object,
        point: 0,
        tells: true,
    };
    run(it.fd, queue, CODE, &[tell]);
    let mut words: Words<6> = [object, 1, 0, 0, 0, 0];
    let result = ask(it.fd, GIVE_OBJECT, &mut words);
    let moment = words[2];
    let mut words: Words<2> = [2, moment];
    let import = ask(file, IMPORT_MOMENT, &mut words);
    let mut words: Words<2> = [1, 0];
    let export = ask(file, EXPORT_MOMENT, &mut words);
    let copy = words[1] as i32;
    checks.that(
        "news about work goes with a buffer",
        result == 0 && import == 0 && export == 0 && !is_readable(copy, 20),
    );
    let there = create_object(other.fd);
    let mut words: Words<6> = [there, 1, copy as u32, 0, 0, 0];
    let took = ask(other.fd, TAKE_OBJECT, &mut words);
    checks.that(
        "another program waits for it",
        took == 0 && wait_for(other.fd, there, 0, 20) == ETIME,
    );
    it.data.put(200, &[1]);
    let mut facts: Words<14> = [0; 14];
    checks.that(
        "and hears about the end",
        wait_for(other.fd, there, 0, 2000) == 0
            && is_readable(copy, 0)
            && ask(copy, MOMENT_FACTS, &mut facts) == 0
            && facts[8] == 1,
    );
    for file in [file, moment as i32, copy] {
        let _ = sys::close(file);
    }
}

fn is_readable(fd: i32, limit_ms: i32) -> bool {
    let mut files = [sys::PollFd {
        fd,
        events: 1,
        revents: 0,
    }];
    sys::poll(files.as_mut_ptr(), 1, limit_ms) == 1
}

fn check_errors(checks: &mut Checks, it: &Setting) {
    let fd = it.fd;
    let good = Change {
        buffer: it.data.name,
        len: PAGE as u64,
        start: 0x60_0000,
        ..Change::default()
    };
    for (what, change, error) in [
        (
            "no such buffer",
            Change {
                buffer: 999,
                ..good
            },
            ENOENT,
        ),
        ("no length", Change { len: 0, ..good }, EINVAL),
        ("half a page", Change { len: 2048, ..good }, EINVAL),
        (
            "an address inside a page",
            Change { start: 5, ..good },
            EINVAL,
        ),
        (
            "behind the end of the buffer",
            Change {
                offset: 4 * PAGE as u64,
                ..good
            },
            EINVAL,
        ),
        (
            "a sum that wraps around",
            Change {
                offset: !0xfff,
                ..good
            },
            EINVAL,
        ),
        (
            "an address that is too high",
            Change {
                start: 1 << 48,
                ..good
            },
            EINVAL,
        ),
        (
            "addresses that wrap around",
            Change {
                start: !0xfff,
                len: 0x2000,
                ..good
            },
            EINVAL,
        ),
        (
            "an unknown kind of memory",
            Change { kind: 9, ..good },
            EINVAL,
        ),
        ("an unknown change", Change { what: 9, ..good }, EINVAL),
        (
            "an unknown flag",
            Change {
                flags: 1 << 20,
                ..good
            },
            EINVAL,
        ),
    ] {
        checks.is(
            &format!("bind: {what}"),
            bind(fd, it.vm, change, &[]),
            error,
        );
    }
    checks.is("bind: no such space", bind(fd, 99, good, &[]), ENOENT);
    let error = |result: Result<u32, isize>| result.err().unwrap_or(0);
    checks.is(
        "a buffer without a length",
        error(create_buffer(fd, 0, 0, 1)),
        EINVAL,
    );
    checks.is("half a page", error(create_buffer(fd, 100, 0, 1)), EINVAL);
    checks.is(
        "a picture in the caches",
        error(create_buffer(fd, PAGE, 2, 1)),
        EINVAL,
    );
    checks.is("no caching", error(create_buffer(fd, PAGE, 0, 0)), EINVAL);
    checks.is(
        "too much memory",
        error(create_buffer(fd, 1 << 40, 0, 1)),
        ENOMEM,
    );
    checks.is("a space with faults", error(create_vm(fd, 4)), EINVAL);
    checks.is(
        "no such engine",
        error(create_queue(fd, it.vm, 4, 1)),
        EINVAL,
    );
    checks.is("no such space", error(create_queue(fd, 99, 0, 1)), ENOENT);
    checks.is(
        "no such priority",
        error(create_queue(fd, it.vm, 0, 3)),
        EINVAL,
    );
    checks.is("no such queue", run(fd, 999, CODE, &[]), ENOENT);
    let queue = create_queue(fd, it.vm, 0, 1).unwrap_or(0);
    let nothing = Sync {
        object: 999,
        point: 0,
        tells: true,
    };
    checks.is("no such object", run(fd, queue, CODE, &[nothing]), ENOENT);
    let empty = Sync {
        object: create_object(fd),
        point: 0,
        tells: false,
    };
    checks.is(
        "an object without work",
        run(fd, queue, CODE, &[empty]),
        EINVAL,
    );
    checks.is(
        "commands between numbers",
        run(fd, queue, CODE + 2, &[]),
        EINVAL,
    );
    for start in [1 << 48, HIGH | 0x7fff << 48] {
        checks.is("commands too high", run(fd, queue, start, &[]), EINVAL);
    }
    checks.is("a bad address", sys::ioctl(fd, RUN, 16), EFAULT);
    checks.is(
        "an unknown request",
        sys::ioctl(fd, 0xc008_647f, 16),
        EINVAL,
    );
    let mut words: Words<6> = [queue, 0, 0, 0, 0, 0];
    checks.is("a queue goes away", ask(fd, DESTROY_QUEUE, &mut words), 0);
    checks.is("only once", ask(fd, DESTROY_QUEUE, &mut words), ENOENT);
    let mut words: Words<2> = [empty.object, 0];
    checks.is(
        "an object goes away",
        ask(fd, DESTROY_OBJECT, &mut words),
        0,
    );
    checks.is("only once", ask(fd, DESTROY_OBJECT, &mut words), EINVAL);
    let vm = create_vm(fd, 0).unwrap_or(0);
    let mut words: Words<6> = [vm, 0, 0, 0, 0, 0];
    checks.is("a space goes away", ask(fd, DESTROY_VM, &mut words), 0);
    checks.is("only once", ask(fd, DESTROY_VM, &mut words), ENOENT);
    let name = create_buffer(fd, PAGE, 0, 1).unwrap_or(0);
    let mut words: Words<2> = [name, 0];
    checks.is("a buffer goes away", ask(fd, CLOSE, &mut words), 0);
    checks.is("only once", ask(fd, CLOSE, &mut words), EINVAL);
}

fn check_facts(checks: &mut Checks, fd: i32) {
    let mut name = [0u8; 8];
    let mut words: Words<16> = [0; 16];
    words[4] = 8;
    [words[6], words[7]] = halves(name.as_mut_ptr() as u64);
    checks.that(
        "programs find the driver of Linux",
        ask(fd, VERSION, &mut words) == 0 && name.starts_with(b"xe\0"),
    );
    let mut link = [0u8; 64];
    let path = c"/sys/dev/char/226:128/device/driver";
    let len = sys::readlink(path.as_ptr().cast(), &mut link);
    checks.that("and the link to it", {
        let link = link.get(..usize::try_from(len).unwrap_or(0));
        link.is_some_and(|link| link.ends_with(b"/drivers/xe"))
    });
    let mut buffer = [0u32; 64];
    let mut size_of = |kind: u32| {
        let mut words: Words<10> = [0; 10];
        words[2] = kind;
        match ask(fd, QUERY, &mut words) {
            0 => {
                let size = words[3];
                [words[4], words[5]] = halves(buffer.as_mut_ptr() as u64);
                ask(fd, QUERY, &mut words);
                size as isize
            }
            error => error,
        }
    };
    let sizes = [0, 1, 2, 3, 4, 5, 7, 99].map(&mut size_of);
    checks.that(
        &format!("they can ask about it ({sizes:?})"),
        sizes == [8 + 4 * 32, 96, 48, 104, 0, 36, ENODEV, EINVAL],
    );
    size_of(2);
    print(&format!("The GPU is {:#x}.\n", buffer[2]));
}

/// A value in the memory of the program, which an engine writes
fn check_values(checks: &mut Checks, it: &Setting) {
    let wait = |index: usize, value: u32, limit: u64| {
        let mut words: Words<18> = [0; 18];
        [words[2], words[3]] = halves((it.data.place + index * 4) as u64);
        words[6] = value;
        [words[8], words[9]] = [u32::MAX, 0];
        [words[10], words[11]] = halves(limit);
        ask(it.fd, WAIT_VALUE, &mut words)
    };
    it.data.put(150, &[0]);
    checks.that("no value comes by itself", wait(150, 4, 5_000_000) == ETIME);
    it.try_out(0, &store(DATA + 600, 4), 0);
    checks.that("a value is waited for", wait(150, 4, NANOS) == 0);
}

/// A program that ends in the middle of its work must not disturb others.
fn check_ends(checks: &mut Checks) {
    let status = status_of(|| {
        let Some(it) = Setting::new() else {
            return 1;
        };
        it.code.put(0, &turn_for_ever(CODE));
        let queue = create_queue(it.fd, it.vm, 0, 1).unwrap_or(0);
        i32::from(run(it.fd, queue, CODE, &[]) != 0)
    });
    let is_right = status == 0;
    let start = now();
    let it = Setting::new();
    let works =
        it.is_some_and(|it| it.try_out(0, &store(DATA, 8), 5000).0 == 0 && it.data.get(0) == 8);
    let passed = (now() - start) / 1_000_000;
    checks.that(
        &format!("a program can end in the middle of its work ({passed} ms)"),
        is_right && works,
    );
}

fn measure() {
    let Some(it) = Setting::new() else {
        print("gpu_check: there is no GPU\n");
        return;
    };
    const ROUNDS: u64 = 2000;
    for (class, name) in ENGINES.iter().enumerate() {
        it.code.put(0, &store(DATA, 1));
        let queue = create_queue(it.fd, it.vm, class as u32, 1).unwrap_or(0);
        let object = create_object(it.fd);
        let tell = [Sync {
            object,
            point: 0,
            tells: true,
        }];
        let mut handing_in = 0;
        let mut times: Vec<u64> = Vec::new();
        for _ in 0..ROUNDS {
            let start = now();
            run(it.fd, queue, CODE, &tell);
            handing_in += now() - start;
            wait_for(it.fd, object, 0, 1000);
            times.push(now() - start);
        }
        times.sort_unstable();
        let start = now();
        for _ in 0..ROUNDS {
            run(it.fd, queue, CODE, &tell);
        }
        wait_for(it.fd, object, 0, 5000);
        let many = (now() - start) / ROUNDS;
        print(&format!(
            "{name}: handing in {} ns, until its end {} ns, slowest of 100 {} ns, many at once \
             {many} ns each\n",
            handing_in / ROUNDS,
            times[times.len() / 2],
            times[times.len() * 99 / 100],
        ));
    }
    let start = now();
    let count = 64;
    for _ in 0..count {
        let name = create_buffer(it.fd, 1 << 20, 0, 1).unwrap_or(0);
        let change = Change {
            buffer: name,
            len: 1 << 20,
            start: 0x1000_0000,
            ..Change::default()
        };
        bind(it.fd, it.vm, change, &[]);
        ask(it.fd, CLOSE, &mut [name, 0]);
    }
    print(&format!(
        "a buffer of 1 MiB: {} us\n",
        (now() - start) / count / 1000
    ));
}

fn main(args: &[&[u8]]) -> i32 {
    if args.get(1) == Some(&b"speed".as_slice()) {
        measure();
        return 0;
    }
    let mut checks = Checks::new("gpu_check", args.len() > 1);
    let Some(it) = Setting::new() else {
        print("gpu_check: there is no GPU\n");
        return 1;
    };
    check_facts(&mut checks, it.fd);
    check_work(&mut checks, &it);
    check_waiting(&mut checks, &it);
    check_urgent(&mut checks, &it);
    check_values(&mut checks, &it);
    check_memory(&mut checks, &it);
    check_changes(&mut checks);
    check_sharing(&mut checks, &it);
    check_errors(&mut checks, &it);
    check_ends(&mut checks);
    check_hangs(&mut checks, &it);
    checks.finish()
}

ristux_userland::program_main!(main);
