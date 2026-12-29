//! `ioctl` for `/dev/dri/renderD128` and what comes from it, with the numbers and structures of
//! Linux: those of the driver `xe`, and those that all drivers there have in common.

use alloc::{sync::Arc, vec::Vec};

use super::{
    ECANCELED, EFAULT, EINVAL, EIO, ENODEV, ENOENT, ENOMEM, ENOTTY, EPERM, O_CLOEXEC, RESTART,
    display::Request, files,
};
use crate::{
    drivers::gpu::{
        self,
        fence::Fence,
        queue::Queue,
        sharing::{Buffer, Client, Entry, Moment, SyncObject},
        vm::{Change, New, Vm},
    },
    fs::{File, special::Special},
    memory::{self, address_space::SharedMemory, frame_allocator::FRAME_SIZE, uaccess},
    process,
    sched::{self, Event, WaitError},
    security::sandbox,
    time,
};

const ETIME: i64 = -62;
const PAGE: u64 = FRAME_SIZE as u64;
/// Addresses of the engines have so many bits.
const ADDRESS_BITS: u64 = 48;
/// The part of a file for `mmap` that belongs to one buffer
const BUFFER_SHIFT: u32 = 32;
/// So many things fit into one request.
const MOST: usize = 1024;
/// The kinds of memory that `registers::set_up` has told the GPU
const MEMORY_KINDS: u32 = 4;

/// Priorities of queues
const NORMAL: i32 = 1;
const HIGH: i32 = 2;

/// Answers a request about the GPU, or gives nothing if the file is another one.
pub(super) fn ioctl(file: &File, request: u64, argp: usize) -> Option<Result<u64, i64>> {
    let size = (request >> 16 & 0x3fff) as usize;
    let number = request & 0xff;
    match (file.special()?, (request >> 8 & 0xff) as u8) {
        (Special::Graphics(client), b'd') => Some(answer(client, number, size, argp)),
        (Special::Buffer(buffer), b'b') => Some(about_buffer(buffer, number, argp)),
        (Special::Moment(moment), b'>') => Some(about_moment(moment, number, argp)),
        _ => None,
    }
}

fn answer(client: &Arc<Client>, number: u64, size: usize, argp: usize) -> Result<u64, i64> {
    match number {
        0x00 => {
            let mut request = Request::<64>::read_part(argp, size)?;
            request.set(0, 1);
            request.set(4, 1);
            request.set(8, 0);
            request.text(16, "xe")?;
            request.text(32, "20240203")?;
            request.text(48, "Intel Xe2 Graphics")?;
            request.write()
        }
        0x09 => {
            let request = Request::<8>::read_part(argp, size)?;
            client.remove_buffer(request.get(0)).ok_or(EINVAL)?;
            Ok(0)
        }
        0x0c => {
            let mut request = Request::<16>::read_part(argp, size)?;
            let value = match request.get_long(0) {
                // Buffers from and to others, and objects to wait for, also with points
                0x5 => 3,
                0x6 | 0x13 | 0x14 => 1,
                _ => return Err(EINVAL),
            };
            request.set_long(8, value);
            request.write()
        }
        0x2d => give_buffer(client, argp),
        0x2e => take_buffer(client, argp),
        0x40 => query(client, size, argp),
        0x41 => create_buffer(client, size, argp),
        0x42 => {
            let mut request = Request::<40>::read_part(argp, size)?;
            let name = request.get(8);
            if request.get_long(0) != 0 || request.get(12) != 0 {
                return Err(EINVAL);
            }
            client.buffer(name).ok_or(ENOENT)?;
            request.set_long(16, u64::from(name) << BUFFER_SHIFT);
            request.write()
        }
        0x43 => create_vm(client, size, argp),
        0x44 => {
            let request = Request::<24>::read_part(argp, size)?;
            client.remove_vm(request.get(0)).ok_or(ENOENT)?;
            Ok(0)
        }
        0x45 => bind(client, size, argp),
        0x46 => create_queue(client, size, argp),
        0x47 => {
            let request = Request::<24>::read_part(argp, size)?;
            match client.remove_entry(request.get(0)).ok_or(ENOENT)? {
                Entry::Queue(queue) => client.gpu().abandon(&queue),
                Entry::Changes(_) => {}
            }
            Ok(0)
        }
        0x48 => {
            let mut request = Request::<40>::read_part(argp, size)?;
            let is_broken = match client.entry(request.get(8)).ok_or(ENOENT)? {
                Entry::Queue(queue) => queue.is_broken(),
                Entry::Changes(_) => false,
            };
            if request.get(12) != 0 {
                return Err(EINVAL);
            }
            request.set_long(16, is_broken.into());
            request.write()
        }
        0x49 => run(client, size, argp),
        0x4a => wait_for_value(client, size, argp),
        // Addresses that an engine did not find. It goes on with zeros there, or the queue ends.
        0x4f => {
            let mut request = Request::<56>::read_part(argp, size)?;
            client.vm(request.get(8)).ok_or(ENOENT)?;
            if request.get(12) != 0 {
                return Err(EINVAL);
            }
            request.set(16, 0);
            request.write()
        }
        0xbf => {
            let mut request = Request::<8>::read_part(argp, size)?;
            let flags = request.get(4);
            if flags & !1 != 0 {
                return Err(EINVAL);
            }
            let object = SyncObject::new(flags != 0);
            let name = client.add_object(object).map_err(files::errno)?;
            request.set(0, name);
            request.write().inspect_err(|_| {
                client.remove_object(name);
            })
        }
        0xc0 => {
            let request = Request::<8>::read_part(argp, size)?;
            client.remove_object(request.get(0)).ok_or(EINVAL)?;
            Ok(0)
        }
        0xc1 => give_object(client, size, argp),
        0xc2 => take_object(client, size, argp),
        0xc3 => wait_for_objects(client, size, argp, false),
        0xca => wait_for_objects(client, size, argp, true),
        0xc4 | 0xc5 => {
            let request = Request::<16>::read_part(argp, size)?;
            for object in objects(client, request.get_long(0), request.get(8))? {
                match number {
                    0xc4 => object.reset(),
                    _ => object.set(0, Vec::new()),
                }
            }
            Ok(0)
        }
        0xcb | 0xcd => {
            let request = Request::<24>::read_part(argp, size)?;
            let (count, flags) = (request.get(16), request.get(20));
            let is_added = number == 0xcb && flags == 1;
            if flags != 0 && !is_added {
                return Err(EINVAL);
            }
            let objects = objects(client, request.get_long(0), count)?;
            let place = request.get_long(8);
            if number == 0xcb {
                let points = objects.iter().map(|object| object.point(is_added));
                write_longs(place, points)?;
            } else {
                let points = read_longs(place, count)?;
                for (object, point) in objects.iter().zip(points) {
                    object.set(point, Vec::new());
                }
            }
            Ok(0)
        }
        0xcc => {
            let request = Request::<32>::read_part(argp, size)?;
            let from = client.object(request.get(0)).ok_or(ENOENT)?;
            let to = client.object(request.get(4)).ok_or(ENOENT)?;
            let fences = match request.get(24) {
                0 => from.find(request.get_long(8)).ok_or(EINVAL)?,
                2 => wait_until(None, |events| {
                    events.push(from.event());
                    from.find(request.get_long(8)).map(Ok)
                })?,
                _ => return Err(EINVAL),
            };
            to.set(request.get_long(16), fences);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// Waits until `check` gives something. It says what else could change that, which can be something
/// else each time.
fn wait_until<T>(
    deadline: Option<u64>,
    mut check: impl FnMut(&mut Vec<Event>) -> Option<Result<T, i64>>,
) -> Result<T, i64> {
    let mut events = Vec::new();
    loop {
        let step = sched::wait_for(&events, deadline, || {
            let mut now = Vec::new();
            match check(&mut now) {
                Some(result) => Some(Ok(result)),
                None if now != events => Some(Err(now)),
                None => None,
            }
        });
        match step {
            Ok(Ok(result)) => return result,
            Ok(Err(now)) => events = now,
            Err(WaitError::Interrupted) => return Err(RESTART),
            Err(WaitError::TimedOut) => return Err(ETIME),
            Err(WaitError::OutOfMemory) => return Err(ENOMEM),
        }
    }
}

fn read_longs(place: u64, count: u32) -> Result<Vec<u64>, i64> {
    let numbers = read_list(place, count as usize, 8)?;
    let numbers = numbers.chunks_exact(8).map(|bytes| {
        let bytes = bytes.first_chunk().expect("eight bytes");
        u64::from_le_bytes(*bytes)
    });
    Ok(numbers.collect())
}

fn write_longs(place: u64, numbers: impl Iterator<Item = u64>) -> Result<(), i64> {
    let bytes: Vec<u8> = numbers.flat_map(u64::to_le_bytes).collect();
    Ok(uaccess::write_bytes(place as usize, &bytes)?)
}

fn read_list(place: u64, count: usize, size: usize) -> Result<Vec<u8>, i64> {
    if count > MOST {
        return Err(EINVAL);
    }
    let mut bytes = alloc::vec![0; count * size];
    uaccess::read_bytes(place as usize, &mut bytes)?;
    Ok(bytes)
}

/// The objects with the names in a list, which must not be empty.
fn objects(client: &Client, place: u64, count: u32) -> Result<Vec<Arc<SyncObject>>, i64> {
    if count == 0 {
        return Err(EINVAL);
    }
    let names = read_list(place, count as usize, 4)?;
    let names = names.chunks_exact(4).map(|bytes| {
        let bytes = bytes.first_chunk().expect("four bytes");
        u32::from_le_bytes(*bytes)
    });
    names
        .map(|name| client.object(name).ok_or(ENOENT))
        .collect()
}

/// `struct drm_syncobj_wait`, or the longer one with a point for each object.
fn wait_for_objects(
    client: &Client,
    size: usize,
    argp: usize,
    has_points: bool,
) -> Result<u64, i64> {
    const ALL: u32 = 1;
    const FOR_SUBMIT: u32 = 2;
    const AVAILABLE: u32 = 4;
    const DEADLINE: u32 = 8;

    let mut request = Request::<48>::read_part(argp, size)?;
    let after = if has_points { 8 } else { 0 };
    let limit = request.get_long(8 + after) as i64;
    let count = request.get(16 + after);
    let flags = request.get(20 + after);
    let known = match has_points {
        true => ALL | FOR_SUBMIT | AVAILABLE | DEADLINE,
        false => ALL | FOR_SUBMIT | DEADLINE,
    };
    if flags & !known != 0 {
        return Err(EINVAL);
    }
    let objects = objects(client, request.get_long(0), count)?;
    let points = match has_points {
        true => read_longs(request.get_long(8), count)?,
        false => alloc::vec![0; objects.len()],
    };
    let deadline = Some(limit.max(0) as u64);
    let first = wait_until(deadline, |events| {
        let mut first = None;
        let mut left = 0;
        for (index, (object, point)) in objects.iter().zip(&points).enumerate() {
            let is_done = match object.find(*point) {
                None if flags & (FOR_SUBMIT | AVAILABLE) == 0 => return Some(Err(EINVAL)),
                None => {
                    events.push(object.event());
                    false
                }
                Some(_) if flags & AVAILABLE != 0 => true,
                Some(fences) => {
                    events.extend(fences.iter().map(|fence| fence.event()));
                    fences.is_empty()
                }
            };
            match is_done {
                true => first = first.or(Some(index)),
                false => left += 1,
            }
        }
        let is_over = if flags & ALL != 0 {
            left == 0
        } else {
            first.is_some()
        };
        is_over.then(|| Ok(first.unwrap_or(0)))
    })?;
    request.set(24 + after, first as u32);
    request.write()
}

fn give_object(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const AS_MOMENT: u32 = 1;
    const WITH_POINT: u32 = 2;
    let mut request = Request::<24>::read_part(argp, size)?;
    let object = client.object(request.get(0)).ok_or(EINVAL)?;
    let point = request.get_long(16);
    let special = match request.get(4) {
        0 if point == 0 => Special::SyncObject(object),
        AS_MOMENT => moment(object.find(0).ok_or(EINVAL)?),
        flags if flags == AS_MOMENT | WITH_POINT => moment(object.find(point).ok_or(EINVAL)?),
        _ => return Err(EINVAL),
    };
    let fd = files::add_special(special, O_CLOEXEC as i32)?;
    request.set(8, fd as u32);
    request.write()
}

fn take_object(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const FROM_MOMENT: u32 = 1;
    const WITH_POINT: u32 = 2;
    let mut request = Request::<24>::read_part(argp, size)?;
    let file = files::file(request.get(8) as usize)?;
    let point = request.get_long(16);
    match (request.get(4), file.special()) {
        (0, Some(Special::SyncObject(object))) if point == 0 => {
            let name = client.add_object(Arc::clone(object));
            request.set(0, name.map_err(files::errno)?);
            request.write()
        }
        (flags, Some(Special::Moment(moment)))
            if flags & FROM_MOMENT != 0 && flags & !(FROM_MOMENT | WITH_POINT) == 0 =>
        {
            let object = client.object(request.get(0)).ok_or(ENOENT)?;
            let point = if flags & WITH_POINT != 0 { point } else { 0 };
            object.set(point, moment.fences.clone());
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

fn moment(fences: Vec<Arc<Fence>>) -> Special {
    Special::Moment(Arc::new(Moment { fences }))
}

/// Makes an open file for a buffer.
fn give_buffer(client: &Client, argp: usize) -> Result<u64, i64> {
    const MAY_WRITE: u32 = 2;
    let mut request = Request::<12>::read(argp)?;
    let buffer = client.buffer(request.get(0)).ok_or(ENOENT)?;
    let flags = request.get(4);
    if flags & !(O_CLOEXEC | MAY_WRITE) != 0 {
        return Err(EINVAL);
    }
    let fd = files::add_special(Special::Buffer(buffer), (flags & O_CLOEXEC) as i32)?;
    request.set(8, fd as u32);
    request.write()
}

fn take_buffer(client: &Client, argp: usize) -> Result<u64, i64> {
    let mut request = Request::<12>::read(argp)?;
    let buffer = buffer_of(request.get(8))?;
    request.set(0, client.add_buffer(buffer).map_err(files::errno)?);
    request.write()
}

/// The buffer behind an open file.
pub(super) fn buffer_of(fd: u32) -> Result<Arc<Buffer>, i64> {
    let file = files::file(fd as usize)?;
    match file.special() {
        Some(Special::Buffer(buffer)) => Ok(Arc::clone(buffer)),
        _ => Err(EINVAL),
    }
}

/// `struct dma_buf_sync` and the requests after it.
fn about_buffer(buffer: &Buffer, number: u64, argp: usize) -> Result<u64, i64> {
    const READS: u64 = 1;
    const WRITES: u64 = 2;
    const ENDS: u64 = 4;
    match number {
        // A program begins or ends to use it with the CPU.
        0 => {
            let flags = Request::<8>::read(argp)?.get_long(0);
            if flags & (READS | WRITES) == 0 || flags & !(READS | WRITES | ENDS) != 0 {
                return Err(EINVAL);
            }
            if flags & ENDS == 0 {
                let work = buffer.work(flags & WRITES != 0);
                wait_until(None, |events| {
                    let left = work.iter().filter(|fence| !fence.is_done());
                    events.extend(left.map(|fence| fence.event()));
                    events.is_empty().then_some(Ok(()))
                })?;
            }
            Ok(0)
        }
        // A name for people who look for mistakes
        1 => Ok(0),
        2 | 3 => {
            let mut request = Request::<8>::read(argp)?;
            let flags = u64::from(request.get(0));
            if flags & (READS | WRITES) == 0 || flags & !(READS | WRITES) != 0 {
                return Err(EINVAL);
            }
            let writes = flags & WRITES != 0;
            if number == 2 {
                let fd = files::add_special(moment(buffer.work(writes)), O_CLOEXEC as i32)?;
                request.set(4, fd as u32);
                return request.write();
            }
            let file = files::file(request.get(4) as usize)?;
            let Some(Special::Moment(moment)) = file.special() else {
                return Err(EINVAL);
            };
            buffer.add_work(&moment.fences, writes);
            Ok(0)
        }
        _ => Err(ENOTTY),
    }
}

/// The requests for a `sync_file`.
fn about_moment(this: &Moment, number: u64, argp: usize) -> Result<u64, i64> {
    const PART: usize = 80;
    let state = |fence: &Fence| match (fence.is_done(), fence.has_failed()) {
        (false, _) => 0,
        (true, false) => 1,
        (true, true) => EIO as i32 as u32,
    };
    match number {
        3 => {
            let mut request = Request::<48>::read(argp)?;
            if request.get(40) != 0 {
                return Err(EINVAL);
            }
            let file = files::file(request.get(32) as usize)?;
            let Some(Special::Moment(other)) = file.special() else {
                return Err(ENOENT);
            };
            let fences = this.fences.iter().chain(&other.fences).cloned();
            let fd = files::add_special(moment(fences.collect()), O_CLOEXEC as i32)?;
            request.set(36, fd as u32);
            request.write()
        }
        4 => {
            let mut request = Request::<56>::read(argp)?;
            if request.get(36) != 0 {
                return Err(EINVAL);
            }
            let states: Vec<u32> = this.fences.iter().map(|fence| state(fence)).collect();
            let worst = states.iter().copied().max_by_key(|state| match state {
                1 => 0,
                0 => 1,
                _ => 2,
            });
            let room = request.get(40) as usize;
            // Something that is always done, if there is nothing else
            let count = this.fences.len().max(1);
            if room != 0 {
                if room < count {
                    return Err(EINVAL);
                }
                let mut list = alloc::vec![0; count * PART];
                for (index, part) in list.chunks_exact_mut(PART).enumerate() {
                    let time = this.fences.get(index).map_or(0, |fence| fence.time());
                    let state = states.get(index).copied().unwrap_or(1);
                    part[..8].copy_from_slice(b"timeline");
                    part[32..34].copy_from_slice(b"xe");
                    part[64..68].copy_from_slice(&state.to_le_bytes());
                    part[72..80].copy_from_slice(&time.to_le_bytes());
                }
                uaccess::write_bytes(request.get_long(48) as usize, &list)?;
            }
            request.bytes_mut()[..32].fill(0);
            request.bytes_mut()[..6].copy_from_slice(b"ristux");
            request.set(32, worst.unwrap_or(1));
            request.set(40, count as u32);
            request.write()
        }
        5 => Ok(0),
        _ => Err(ENOTTY),
    }
}

/// `struct drm_xe_device_query`: with the size 0, a program asks for the size.
fn query(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    let mut request = Request::<40>::read_part(argp, size)?;
    if request.get_long(0) != 0 {
        return Err(EINVAL);
    }
    let gpu = client.gpu();
    let mut answer = Vec::new();
    let add = |answer: &mut Vec<u8>, numbers: &[u32]| {
        answer.extend(numbers.iter().flat_map(|number| number.to_le_bytes()));
    };
    let kind = request.get(8);
    match kind {
        // The engines: a class, a number, and the part of the GPU, each with 16 bits
        0 => {
            add(&mut answer, &[gpu::ENGINES.len() as u32, 0]);
            for class in 0..gpu::ENGINES.len() as u32 {
                add(&mut answer, &[class, 0, 0, 0, 0, 0, 0, 0]);
            }
        }
        // The memory, of which there is one kind
        1 => {
            let frames = memory::stats().frames;
            let total = (frames.total_frames * FRAME_SIZE) as u64;
            add(&mut answer, &[1, 0, 0, FRAME_SIZE as u32]);
            answer.extend(total.to_le_bytes());
            answer.resize(8 + 88, 0);
        }
        2 => {
            let revision = u32::from(gpu.device.revision());
            let device = revision << 16 | u32::from(gpu.device.device_id);
            add(&mut answer, &[5, 0]);
            for value in [
                u64::from(device),
                0,
                PAGE,
                ADDRESS_BITS,
                highest_priority() as u64,
            ] {
                answer.extend(value.to_le_bytes());
            }
        }
        // The parts of the GPU, of which there is one, with the speed of its clock, the memory that
        // is near, and its version
        3 => {
            add(&mut answer, &[1, 0, 0, 0, 0, gpu.facts.ticks, 1, 0, 0, 0]);
            answer.extend(12u16.to_le_bytes());
            answer.resize(8 + 96, 0);
        }
        // What the firmware knows about the hardware, which programs only need for later ones
        4 => {}
        5 => {
            let pairs = gpu.facts.units;
            let units = (0..8).filter(|bit| pairs >> bit & 1 != 0);
            let units = units.fold(0, |units, bit| units | 0b11 << (2 * bit));
            for (kind, mask) in [(1, gpu.facts.subslices), (2, 0), (4, units)] {
                add(&mut answer, &[kind << 16, 4, mask]);
            }
        }
        6 => return compare_clocks(client, request),
        // Firmware and protected sessions, which are not used
        7 | 9 => return Err(ENODEV),
        _ => return Err(EINVAL),
    }
    let room = request.get(12) as usize;
    if room == 0 {
        request.set(12, answer.len() as u32);
        return request.write();
    }
    if room != answer.len() {
        return Err(EINVAL);
    }
    uaccess::write_bytes(request.get_long(16) as usize, &answer)?;
    Ok(0)
}

/// `struct drm_xe_query_engine_cycles`: the clock of an engine and that of the CPU.
fn compare_clocks(client: &Client, mut request: Request<40>) -> Result<u64, i64> {
    const SIZE: u32 = 40;
    const CLOCK_MONOTONIC: u32 = 1;
    const CLOCK_MONOTONIC_RAW: u32 = 4;
    const CLOCK_BOOTTIME: u32 = 7;
    match request.get(12) {
        0 => {
            request.set(12, SIZE);
            return request.write();
        }
        SIZE => {}
        _ => return Err(EINVAL),
    }
    let mut answer = Request::<40>::read(request.get_long(16) as usize)?;
    let (class, instance) = (answer.get(0) & 0xffff, answer.get(0) >> 16);
    if class as usize >= gpu::ENGINES.len() || instance != 0 || answer.get(4) & 0xffff != 0 {
        return Err(EINVAL);
    }
    if !matches!(
        answer.get(8),
        CLOCK_MONOTONIC | CLOCK_MONOTONIC_RAW | CLOCK_BOOTTIME
    ) {
        return Err(EINVAL);
    }
    let before = time::uptime_nanos();
    let ticks = client.gpu().ticks(class as usize);
    let after = time::uptime_nanos();
    answer.set(12, 36);
    answer.set_long(16, ticks);
    answer.set_long(24, before);
    answer.set_long(32, after - before);
    answer.write()
}

fn create_buffer(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const LATER: u32 = 1;
    const FOR_SCREEN: u32 = 2;
    const VISIBLE: u32 = 4;
    const NOT_COMPRESSED: u32 = 8;
    const CACHED: u32 = 1;
    const UNCACHED: u32 = 2;
    let mut request = Request::<56>::read_part(argp, size)?;
    let (len, flags) = (request.get_long(8), request.get(20));
    let caching = request.get(32) & 0xffff;
    if request.get_long(0) != 0
        || len == 0
        || !len.is_multiple_of(PAGE)
        || request.get(16) != 1
        || flags & !(LATER | FOR_SCREEN | VISIBLE | NOT_COMPRESSED) != 0
        || !matches!(caching, CACHED | UNCACHED)
        || flags & FOR_SCREEN != 0 && caching != UNCACHED
    {
        return Err(EINVAL);
    }
    let owner = request.get(24);
    if owner != 0 {
        client.vm(owner).ok_or(ENOENT)?;
    }
    if len >= 1 << BUFFER_SHIFT {
        return Err(ENOMEM);
    }
    let buffer = new_buffer(len as usize, caching == UNCACHED)?;
    let name = client.add_buffer(buffer).map_err(files::errno)?;
    request.set(28, name);
    request.write().inspect_err(|_| {
        client.remove_buffer(name);
    })
}

/// A buffer, if this computer and the sandbox have room for it.
pub(super) fn new_buffer(len: usize, is_uncached: bool) -> Result<Arc<Buffer>, i64> {
    /// The rest is for everything else.
    const LEFT: usize = 32 * 1024 * 1024 / FRAME_SIZE;
    let free = memory::stats().frames.free_frames;
    if len / FRAME_SIZE > free.saturating_sub(LEFT) {
        return Err(ENOMEM);
    }
    let place = process::current_sandbox().map_or(0, |sandbox| sandbox.place());
    let buffer = Buffer::new(len, is_uncached, place).map_err(files::errno)?;
    match sandbox::over_limit(place) {
        Some(_) => Err(ENOMEM),
        None => Ok(buffer),
    }
}

fn create_vm(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const HAS_EMPTY_PAGE: u32 = 1;
    /// Work without an end, which `recover` stops like all other
    const IS_LONG: u32 = 2;
    const NEVER_TOO_MUCH: u32 = 8;
    let mut request = Request::<32>::read_part(argp, size)?;
    let flags = request.get(8);
    if request.get_long(0) != 0 || flags & !(HAS_EMPTY_PAGE | IS_LONG | NEVER_TOO_MUCH) != 0 {
        return Err(EINVAL);
    }
    let vm = Vm::new(flags & HAS_EMPTY_PAGE != 0).map_err(|_| ENOMEM)?;
    let name = client.add_vm(vm).map_err(files::errno)?;
    request.set(12, name);
    request.write().inspect_err(|_| {
        client.remove_vm(name);
    })
}

fn highest_priority() -> i32 {
    match files::user().may_administer() {
        true => HIGH,
        false => NORMAL,
    }
}

fn create_queue(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const QUICKLY: u32 = 1;
    const CHANGES: u32 = 5;
    let mut request = Request::<48>::read_part(argp, size)?;
    let (width, places) = (request.get(8) & 0xffff, request.get(8) >> 16);
    if request.get(16) & !QUICKLY != 0 || width != 1 || places == 0 || places > 16 {
        return Err(EINVAL);
    }
    let mut priority = NORMAL;
    let mut next = request.get_long(0);
    for _ in 0..16 {
        if next == 0 {
            break;
        }
        let extension = Request::<48>::read(next as usize)?;
        if extension.get(8) != 0 {
            return Err(EINVAL);
        }
        let value = extension.get_long(24);
        match extension.get(16) {
            0 if value > HIGH as u64 => return Err(EINVAL),
            0 if value as i32 > highest_priority() => return Err(EPERM),
            0 => priority = value as i32,
            // Its share of the time is the same as that of others, and the last one is about
            // chips that come later.
            1 | 6 => {}
            2 if value == 0 => {}
            2 => return Err(ENODEV),
            _ => return Err(EINVAL),
        }
        next = extension.get_long(0);
    }
    if next != 0 {
        return Err(EINVAL);
    }
    let vm = client.vm(request.get(12)).ok_or(ENOENT)?;
    // All of them would do.
    let places = read_list(request.get_long(24), places as usize, 8)?;
    let numbers = |place: &[u8]| {
        let number = |at: usize| u32::from(u16::from_le_bytes([place[at], place[at + 1]]));
        (number(0), number(2), number(4))
    };
    let first = numbers(&places);
    for place in places.chunks_exact(8) {
        let (class, instance, part) = numbers(place);
        let is_known = (class as usize) < gpu::ENGINES.len() || class == CHANGES;
        if !is_known || class != first.0 || instance != 0 || part != 0 {
            return Err(EINVAL);
        }
    }
    let entry = match first.0 {
        CHANGES => Entry::Changes(vm),
        class => {
            let queue = client.gpu().make_queue(class as usize, vm, priority);
            Entry::Queue(queue.ok_or(ENOMEM)?)
        }
    };
    let name = client.add_entry(entry).map_err(files::errno)?;
    request.set(20, name);
    request.write().inspect_err(|_| {
        client.remove_entry(name);
    })
}

/// What work waits for, and who waits for it.
#[derive(Default)]
struct Syncs {
    waits: Vec<Arc<Fence>>,
    tells: Vec<(Arc<SyncObject>, u64)>,
    /// Addresses, and what will be there
    writes: Vec<(u64, u64)>,
}

impl Syncs {
    /// A list of `struct drm_xe_sync`.
    fn read(client: &Client, place: u64, count: u32) -> Result<Self, i64> {
        const SIZE: usize = 48;
        const TELLS: u32 = 1;
        let mut syncs = Self::default();
        if count as usize > MOST {
            return Err(EINVAL);
        }
        for index in 0..count as usize {
            let place = (place as usize).checked_add(index * SIZE).ok_or(EFAULT)?;
            let sync = Request::<SIZE>::read(place)?;
            let (kind, flags, point) = (sync.get(8), sync.get(12), sync.get_long(24));
            if sync.get_long(0) != 0 || flags & !TELLS != 0 {
                return Err(EINVAL);
            }
            let point = match kind {
                0 => 0,
                1 if point == 0 && flags == TELLS => return Err(EINVAL),
                1 => point,
                2 if flags != TELLS || !sync.get_long(16).is_multiple_of(8) => {
                    return Err(EINVAL);
                }
                2 => {
                    syncs.writes.push((sync.get_long(16), point));
                    continue;
                }
                _ => return Err(EINVAL),
            };
            let object = client.object(sync.get(16)).ok_or(ENOENT)?;
            if flags == TELLS {
                syncs.tells.push((object, point));
            } else {
                syncs.waits.extend(object.find(point).ok_or(EINVAL)?);
            }
        }
        Ok(syncs)
    }

    fn tell(&self, fence: &Arc<Fence>) {
        for (object, point) in &self.tells {
            object.set(*point, alloc::vec![Arc::clone(fence)]);
        }
    }
}

/// Mesa names commands as the processor would: with the highest bit of the address in all above it.
fn short(address: u64) -> Option<u64> {
    let above = 64 - ADDRESS_BITS;
    let short = address << above >> above;
    let long = ((address << above) as i64 >> above) as u64;
    (address == short || address == long).then_some(short)
}

/// `struct drm_xe_exec`. Without any commands, it is news about what the queue does before.
fn run(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    let request = Request::<56>::read_part(argp, size)?;
    let entry = client.entry(request.get(8)).ok_or(ENOENT)?;
    let count = request.get(32) & 0xffff;
    let address = request.get_long(24);
    if request.get_long(0) != 0 || count > 1 || !address.is_multiple_of(4) {
        return Err(EINVAL);
    }
    let syncs = Syncs::read(client, request.get_long(16), request.get(12))?;
    let waits = syncs.waits.clone();
    let queue: Arc<Queue> = match entry {
        Entry::Queue(queue) => queue,
        Entry::Changes(_) if count != 0 => return Err(EINVAL),
        Entry::Changes(vm) => {
            let done = Fence::new();
            vm.change(client.gpu(), Vec::new(), waits, Arc::clone(&done))
                .map_err(|_| ENOMEM)?;
            syncs.tell(&done);
            return Ok(0);
        }
    };
    let batches = match count {
        0 => Vec::new(),
        _ => alloc::vec![short(address).ok_or(EINVAL)?],
    };
    let writes = syncs.writes.clone();
    let fence = queue
        .submit(client.gpu(), batches, writes, waits)
        .map_err(|_| ECANCELED)?;
    syncs.tell(&fence);
    Ok(0)
}

/// `struct drm_xe_vm_bind`: changes what is at some addresses, all of it or nothing.
fn bind(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const SIZE: usize = 80;
    let request = Request::<136>::read_part(argp, size)?;
    if request.get_long(0) != 0 {
        return Err(EINVAL);
    }
    let vm = client.vm(request.get(8)).ok_or(ENOENT)?;
    if request.get(12) != 0 {
        match client.entry(request.get(12)).ok_or(ENOENT)? {
            Entry::Changes(other) if Arc::ptr_eq(&other, &vm) => {}
            _ => return Err(EINVAL),
        }
    }
    let count = request.get(20) as usize;
    if count > 1 << 16 {
        return Err(ENOMEM);
    }
    let place = match count {
        1 => argp + 24,
        _ => request.get_long(24) as usize,
    };
    let mut changes = Vec::new();
    for index in 0..count {
        let place = place.checked_add(index * SIZE).ok_or(EFAULT)?;
        let change = Request::<SIZE>::read(place)?;
        add_changes(client, &vm, &change, &mut changes)?;
    }
    let syncs = Syncs::read(client, request.get_long(112), request.get(108))?;
    let done = Fence::new();
    vm.change(
        client.gpu(),
        changes,
        syncs.waits.clone(),
        Arc::clone(&done),
    )
    .map_err(|_| ENOMEM)?;
    syncs.tell(&done);
    if !syncs.writes.is_empty() {
        wait_until(None, |events| {
            events.push(done.event());
            done.is_done().then_some(Ok(()))
        })?;
        for (place, value) in &syncs.writes {
            uaccess::write_bytes(*place as usize, &value.to_le_bytes())?;
        }
    }
    Ok(0)
}

/// One `struct drm_xe_vm_bind_op`.
fn add_changes(
    client: &Client,
    vm: &Vm,
    change: &Request<80>,
    changes: &mut Vec<Change>,
) -> Result<(), i64> {
    const READ_ONLY: u32 = 1;
    const AT_ONCE: u32 = 2;
    const ZEROS: u32 = 4;
    const FOR_REPORT: u32 = 8;
    let name = change.get(8);
    let kind = change.get(12) & 0xffff;
    let [offset, len, start] = [16, 24, 32].map(|at| change.get_long(at));
    let (what, flags) = (change.get(40), change.get(44));
    if change.get_long(0) != 0
        || flags & !(READ_ONLY | AT_ONCE | ZEROS | FOR_REPORT) != 0
        || kind >= MEMORY_KINDS
    {
        return Err(EINVAL);
    }
    if what == 3 {
        let buffer = client.buffer(name).ok_or(ENOENT)?;
        if len != 0 || start != 0 {
            return Err(EINVAL);
        }
        changes.extend(vm.removals(Some(&buffer.memory)));
        return Ok(());
    }
    let end = start.checked_add(len).ok_or(EINVAL)?;
    if len == 0
        || !(start | len).is_multiple_of(PAGE)
        || !(start | len | offset).is_multiple_of(PAGE)
        || end > 1 << ADDRESS_BITS
    {
        return Err(EINVAL);
    }
    let memory = |memory: Arc<SharedMemory>, offset: usize| New::Memory {
        memory,
        offset,
        kind: kind as u8,
        is_writable: flags & READ_ONLY == 0,
    };
    let new = match what {
        0 if flags & ZEROS != 0 && name == 0 && offset == 0 => New::Zeros,
        0 if flags & ZEROS != 0 => return Err(EINVAL),
        0 => {
            let buffer = client.buffer(name).ok_or(ENOENT)?;
            if offset
                .checked_add(len)
                .is_none_or(|end| end > buffer.size as u64)
            {
                return Err(EINVAL);
            }
            memory(Arc::clone(&buffer.memory), offset as usize)
        }
        1 if name == 0 => New::Nothing,
        // Memory of the program itself
        2 if name == 0 && flags & ZEROS == 0 => {
            let place = offset as usize;
            let range = place..place.checked_add(len as usize).ok_or(EFAULT)?;
            let pages = process::share_pages(range, flags & READ_ONLY == 0)?;
            memory(SharedMemory::of(pages), 0)
        }
        // It is there already.
        4 => return Ok(()),
        _ => return Err(EINVAL),
    };
    changes.push(Change { start, end, new });
    Ok(())
}

/// `struct drm_xe_wait_user_fence`: waits for a number in the memory of the program.
fn wait_for_value(client: &Client, size: usize, argp: usize) -> Result<u64, i64> {
    const UNTIL: u32 = 1;
    /// Engines can write without saying so.
    const LOOK_AGAIN: u64 = 1_000_000;
    let mut request = Request::<72>::read_part(argp, size)?;
    let place = request.get_long(8);
    let (how, flags) = (request.get(16) & 0xffff, request.get(16) >> 16);
    let [value, mask, limit] = [24, 32, 40].map(|at| request.get_long(at));
    if request.get_long(0) != 0 || flags & !UNTIL != 0 || how > 5 || !place.is_multiple_of(8) {
        return Err(EINVAL);
    }
    let queue = match request.get(48) {
        0 => None,
        name => Some(client.entry(name).ok_or(ENOENT)?),
    };
    let start = time::uptime_nanos();
    let deadline = match (flags & UNTIL != 0, limit as i64) {
        (true, limit) => limit.max(0) as u64,
        (false, limit) if limit < 0 => u64::MAX,
        (false, limit) => start.saturating_add(limit as u64),
    };
    let result = loop {
        let found = u64::from_le_bytes(uaccess::read_array(place as usize)?) & mask;
        let value = value & mask;
        let is_reached = match how {
            0 => found == value,
            1 => found != value,
            2 => found > value,
            3 => found >= value,
            4 => found < value,
            _ => found <= value,
        };
        if is_reached {
            break Ok(0);
        }
        if matches!(&queue, Some(Entry::Queue(queue)) if queue.is_broken()) {
            break Err(EIO);
        }
        let now = time::uptime_nanos();
        if now >= deadline {
            break Err(ETIME);
        }
        let event = client.gpu().any_work();
        let before = sched::changes(event);
        let until = deadline.min(now + LOOK_AGAIN);
        let step = sched::wait_for(&[event], Some(until), || {
            (sched::changes(event) != before).then_some(())
        });
        if step == Err(WaitError::Interrupted) {
            break Err(super::EINTR);
        }
    };
    if flags & UNTIL == 0 && limit as i64 >= 0 {
        let passed = time::uptime_nanos() - start;
        request.set_long(40, limit.saturating_sub(passed));
        request.write()?;
    }
    result
}
