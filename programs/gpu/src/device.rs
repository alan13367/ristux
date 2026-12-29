//! `/dev/dri/renderD128`, with the requests of Linux's driver `xe`.

use std::{
    fs::File,
    io,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    ptr, slice,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

const PLACE: &str = "/dev/dri/renderD128";
const PAGE: usize = 4096;

const VERSION: u32 = 0xc040_6400;
const CLOSE: u32 = 0x4008_6409;
const GIVE_BUFFER: u32 = 0xc00c_642d;
const TAKE_BUFFER: u32 = 0xc00c_642e;
const QUERY: u32 = 0xc028_6440;
const CREATE_BUFFER: u32 = 0xc038_6441;
const MAP_OFFSET: u32 = 0xc028_6442;
const CREATE_VM: u32 = 0xc020_6443;
const BIND: u32 = 0x4088_6445;
const CREATE_QUEUE: u32 = 0xc030_6446;
const END_QUEUE: u32 = 0x4018_6447;
const RUN: u32 = 0x4038_6449;
const CREATE_OBJECT: u32 = 0xc008_64bf;
const GIVE_OBJECT: u32 = 0xc010_64c1;
const WAIT: u32 = 0xc028_64c3;
const FINISHES_WITH: u32 = 0x4008_6203;

/// The GPU of the N150, and its sisters with the same parts.
const KNOWN: [u32; 5] = [0x46d0, 0x46d1, 0x46d2, 0x46d3, 0x46d4];
/// The engines for 3D, and for decoding videos
const RENDER: u32 = 0;
const VIDEO: u32 = 2;
/// Buffers get addresses from here on. The lowest ones stay free, so that a mistake is noticed.
const FIRST: u64 = 1 << 32;
const LAST: u64 = 1 << 46;
/// Commands and states refer to addresses in areas of 4 GiB, which no buffer crosses.
const AREA: u64 = 1 << 32;

/// How the GPU uses memory through the caches: the numbers of the first entries in its table
const CACHED: u32 = 0;
const UNCACHED: u32 = 1;

pub type Result<T> = io::Result<T>;

/// A request whose structure consists of numbers of 4 bytes.
fn ask(file: &impl AsRawFd, request: u32, words: &mut [u32]) -> Result<()> {
    // The size is a part of the request, so the kernel cannot write more than there is.
    assert!((request >> 16 & 0x3fff) as usize <= size_of_val(words));
    loop {
        // SAFETY: the structure is as long as the kernel expects it to be.
        if unsafe { libc::ioctl(file.as_raw_fd(), request as _, words.as_mut_ptr()) } >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn halves(value: u64) -> [u32; 2] {
    [value as u32, (value >> 32) as u32]
}

fn address<T: ?Sized>(value: &T) -> [u32; 2] {
    halves(ptr::from_ref(value).cast::<()>() as u64)
}

/// Where the next buffer goes, and addresses that are free again.
struct Addresses {
    next: u64,
    free: Vec<(u64, u64)>,
}

/// An open GPU, with addresses and a queue of its own.
pub struct Device {
    file: File,
    vm: u32,
    /// The engine that does its work
    engine: u32,
    queue: AtomicU32,
    /// Tells about the end of the last work.
    end: u32,
    addresses: Mutex<Addresses>,
}

impl Device {
    /// Fails if there is no GPU, or none that is known here.
    pub fn open() -> Result<Arc<Self>> {
        Self::open_engine(RENDER)
    }

    /// The same for decoding videos instead of drawing
    pub fn open_for_videos() -> Result<Arc<Self>> {
        Self::open_engine(VIDEO)
    }

    fn open_engine(engine: u32) -> Result<Arc<Self>> {
        let file = File::options().read(true).write(true).open(PLACE)?;
        let unknown = || io::Error::from(io::ErrorKind::Unsupported);
        let mut name = [0u8; 8];
        let mut words = [0; 16];
        words[4] = name.len() as u32;
        [words[6], words[7]] = halves(name.as_mut_ptr() as u64);
        ask(&file, VERSION, &mut words)?;
        if !name.starts_with(b"xe") || !KNOWN.contains(&(facts(&file)? & 0xffff)) {
            return Err(unknown());
        }
        let mut words = [0; 8];
        ask(&file, CREATE_VM, &mut words)?;
        let vm = words[3];
        let queue = AtomicU32::new(new_queue(&file, vm, engine)?);
        let mut words = [0; 2];
        ask(&file, CREATE_OBJECT, &mut words)?;
        Ok(Arc::new(Self {
            file,
            vm,
            engine,
            queue,
            end: words[0],
            addresses: Mutex::new(Addresses {
                next: FIRST,
                free: Vec::new(),
            }),
        }))
    }

    /// Memory that both the processor and the GPU use through the same caches.
    pub fn buffer(self: &Arc<Self>, len: usize) -> Result<Buffer> {
        self.create(len, 0, 1)
    }

    /// Memory for a picture that the screen reads, which does not look into caches.
    pub fn buffer_for_screen(self: &Arc<Self>, len: usize) -> Result<Buffer> {
        self.create(len, 2, 2)
    }

    fn create(self: &Arc<Self>, len: usize, flags: u32, caching: u32) -> Result<Buffer> {
        let len = len.max(1).next_multiple_of(PAGE);
        let [low, high] = halves(len as u64);
        let mut words = [0, 0, low, high, 1, flags, 0, 0, caching, 0, 0, 0, 0, 0];
        ask(&self.file, CREATE_BUFFER, &mut words)?;
        let kind = if caching == 1 { CACHED } else { UNCACHED };
        let mut buffer = self.adopt(words[7], len, kind)?;
        let mut words = [0; 10];
        words[2] = buffer.name;
        ask(&self.file, MAP_OFFSET, &mut words)?;
        let offset = u64::from(words[4]) | u64::from(words[5]) << 32;
        // SAFETY: this makes a new mapping, and nobody else knows its address.
        let start = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.file.as_raw_fd(),
                offset as _,
            )
        };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        buffer.start = start.cast();
        Ok(buffer)
    }

    /// A buffer of somebody else. This program cannot see what is in it, only the GPU can.
    pub fn take(self: &Arc<Self>, file: BorrowedFd) -> Result<Buffer> {
        // SAFETY: this only asks for the size.
        let len = unsafe { libc::lseek(file.as_raw_fd(), 0, libc::SEEK_END) };
        let len = usize::try_from(len).map_err(|_| io::Error::last_os_error())?;
        let mut words = [0, 0, file.as_raw_fd() as u32];
        ask(&self.file, TAKE_BUFFER, &mut words)?;
        self.adopt(words[0], len, CACHED)
    }

    /// Gives a buffer an address for the GPU.
    fn adopt(self: &Arc<Self>, name: u32, len: usize, kind: u32) -> Result<Buffer> {
        let mut buffer = Buffer {
            device: Arc::clone(self),
            name,
            address: 0,
            len,
            start: ptr::null_mut(),
        };
        if len == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let address = self.find_address(len as u64);
        let address = address.ok_or(io::ErrorKind::OutOfMemory)?;
        if let Err(error) = self.bind(name, kind, address, len as u64) {
            self.free_address(address, len as u64);
            return Err(error);
        }
        buffer.address = address;
        Ok(buffer)
    }

    /// Puts a buffer at an address, or takes away what is there if its name is 0.
    fn bind(&self, name: u32, kind: u32, start: u64, len: u64) -> Result<()> {
        const MAP: u32 = 0;
        const UNMAP: u32 = 1;
        let mut words = [0; 34];
        (words[2], words[5]) = (self.vm, 1);
        (words[8], words[9]) = (name, kind);
        [words[12], words[13]] = halves(len);
        [words[14], words[15]] = halves(start);
        words[16] = if name == 0 { UNMAP } else { MAP };
        ask(&self.file, BIND, &mut words)
    }

    fn find_address(&self, len: u64) -> Option<u64> {
        let mut addresses = self.addresses();
        let len = len.next_multiple_of(PAGE as u64);
        let free = &mut addresses.free;
        if let Some(index) = free.iter().position(|(_, free)| *free == len) {
            return Some(free.swap_remove(index).0);
        }
        let mut start = addresses.next;
        if start / AREA != (start + len - 1) / AREA {
            start = start.next_multiple_of(AREA);
        }
        addresses.next = start + len;
        (addresses.next <= LAST).then_some(start)
    }

    fn free_address(&self, start: u64, len: u64) {
        let len = len.next_multiple_of(PAGE as u64);
        self.addresses().free.push((start, len));
    }

    fn addresses(&self) -> std::sync::MutexGuard<'_, Addresses> {
        // Each change is complete in one step.
        let addresses = self.addresses.lock();
        addresses.unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs commands and waits for their end. After an error, the queue is of no use any more.
    pub fn run(&self, commands: u64, limit: Duration) -> Result<()> {
        self.start(commands)?;
        self.wait(limit)
    }

    /// Runs commands that change a buffer, whose file becomes readable at their end.
    pub fn change(&self, buffer: &OwnedFd, commands: u64) -> Result<()> {
        const AS_FILE: u32 = 1;
        const CHANGES: u32 = 2;
        self.start(commands)?;
        let mut words = [self.end, AS_FILE, 0, 0];
        ask(&self.file, GIVE_OBJECT, &mut words)?;
        // SAFETY: the kernel has just made it for us.
        let end = unsafe { OwnedFd::from_raw_fd(words[2] as i32) };
        ask(
            buffer,
            FINISHES_WITH,
            &mut [CHANGES, end.as_raw_fd() as u32],
        )
    }

    fn start(&self, commands: u64) -> Result<()> {
        const TELLS: u32 = 1;
        let mut end = [0; 12];
        (end[3], end[4]) = (TELLS, self.end);
        let mut words = [0; 14];
        (words[2], words[3], words[8]) = (self.queue.load(Ordering::Relaxed), 1, 1);
        [words[4], words[5]] = address(&end);
        [words[6], words[7]] = halves(commands);
        ask(&self.file, RUN, &mut words)
    }

    /// Waits for the end of what was started last.
    pub fn wait(&self, limit: Duration) -> Result<()> {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: this writes the time there.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
        let now = now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64;
        let until = now + limit.as_nanos() as u64;
        let mut words = [0; 10];
        [words[0], words[1]] = address(&self.end);
        [words[2], words[3]] = halves(until);
        words[4] = 1;
        ask(&self.file, WAIT, &mut words)?;
        // Commands that were stopped have an end, too.
        self.is_well()
    }

    /// Starts again with a new queue after an error. The buffers stay.
    pub fn renew(&self) -> Result<()> {
        let new = new_queue(&self.file, self.vm, self.engine)?;
        let old = self.queue.swap(new, Ordering::Relaxed);
        ask(&self.file, END_QUEUE, &mut [old, 0, 0, 0, 0, 0])
    }

    fn is_well(&self) -> Result<()> {
        const GET_QUEUE: u32 = 0xc028_6448;
        let mut words = [0; 10];
        words[2] = self.queue.load(Ordering::Relaxed);
        ask(&self.file, GET_QUEUE, &mut words)?;
        if words[4] == 0 {
            Ok(())
        } else {
            Err(io::Error::other("the GPU was stuck"))
        }
    }
}

fn new_queue(file: &File, vm: u32, engine: u32) -> Result<u32> {
    let place = [engine, 0u32];
    let mut words = [0; 12];
    (words[2], words[3]) = (1 | 1 << 16, vm);
    [words[6], words[7]] = address(&place);
    ask(file, CREATE_QUEUE, &mut words)?;
    Ok(words[5])
}

/// The number of the GPU, and its revision.
fn facts(file: &File) -> Result<u32> {
    const CONFIG: u32 = 2;
    const NUMBER: usize = 0;
    let mut words = [0; 10];
    words[2] = CONFIG;
    ask(file, QUERY, &mut words)?;
    let mut answer = vec![0u64; words[3] as usize / 8];
    [words[4], words[5]] = halves(answer.as_mut_ptr() as u64);
    ask(file, QUERY, &mut words)?;
    // The first number is how many there are.
    let number = answer.get(1 + NUMBER).copied();
    number
        .map(|it| it as u32)
        .ok_or(io::ErrorKind::InvalidData.into())
}

/// Memory of the GPU.
pub struct Buffer {
    device: Arc<Device>,
    name: u32,
    /// Where the GPU finds it
    pub address: u64,
    pub len: usize,
    /// Where this program finds it, or nothing if it belongs to somebody else
    start: *mut u8,
}

// SAFETY: a buffer is memory like that of a `Vec`, and only its owner uses it.
unsafe impl Send for Buffer {}
// SAFETY: as above. It cannot be changed through a shared reference.
unsafe impl Sync for Buffer {}

impl Buffer {
    pub fn words(&self) -> &[u32] {
        if self.start.is_null() {
            return &[];
        }
        // SAFETY: the mapping is that long, and any bytes are numbers.
        unsafe { slice::from_raw_parts(self.start.cast(), self.len / 4) }
    }

    pub fn words_mut(&mut self) -> &mut [u32] {
        if self.start.is_null() {
            return &mut [];
        }
        // SAFETY: as in `words`, and nobody else has a reference.
        unsafe { slice::from_raw_parts_mut(self.start.cast(), self.len / 4) }
    }

    /// An open file for others that shall use it.
    pub fn file(&self) -> Result<OwnedFd> {
        let mut words = [self.name, libc::O_CLOEXEC as u32 | 2, 0];
        ask(&self.device.file, GIVE_BUFFER, &mut words)?;
        // SAFETY: the kernel has just made it for us.
        Ok(unsafe { OwnedFd::from_raw_fd(words[2] as i32) })
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if !self.start.is_null() {
            // SAFETY: it is a whole mapping, and the last reference to it is gone.
            unsafe { libc::munmap(self.start.cast(), self.len) };
        }
        if self.address != 0
            && self
                .device
                .bind(0, CACHED, self.address, self.len as u64)
                .is_ok()
        {
            self.device.free_address(self.address, self.len as u64);
        }
        let _ = ask(&self.device.file, CLOSE, &mut [self.name, 0]);
    }
}
