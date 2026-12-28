//! The tree of all files: paths, mounts, permissions, and open files.
//!
//! The filesystems know files by number and check nothing. Every path goes
//! through `Vfs::walk`, which checks each directory on the way, and every change
//! goes through one method here, which checks the rest. An open file refers to
//! its number, never to its path, because another file may take the path.
//!
//! The lock of the process table must not be held while a path is used: `/proc`
//! asks the process table. The other order is fine.

use alloc::{
    borrow::Cow,
    boxed::Box,
    collections::BTreeMap,
    format,
    string::{String, ToString},
    sync::{Arc, Weak},
    vec::Vec,
};

pub mod ahead;
mod changing;
mod contents;
mod fences;
pub mod graphics;
mod layers;
mod notices;
mod open_files;
mod points;
pub mod saving;
mod shared;
mod streams;
mod ways;

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::{
    efivars::{self, EfiVars},
    ext2::{Ext2Fs, Purpose},
    fat::{self, FatFs},
    foreign::{self, ForeignFs},
    memfs::MemFs,
    node::{
        BlockDevice, DeviceKind, DirectoryEntry, FsResult, Ino, NAME_MAX, NewContent, NewNode,
        NewTimes, NodeInfo, NodeKind, NodeRights, SoundDevice, VfsError, VolumeStats, buffer,
    },
    procfs::{self, MountList},
    pty::Pty,
    records::{self, ByteRange, LockOwner, Record, Records},
    special::Special,
};
use crate::{
    arch::x86_64::aes,
    console, drivers, firmware,
    initrd::Initrd,
    memory::{frame_allocator::FRAME_SIZE, page_cache},
    process::{self, OpenPlace, Pid, TerminalUse},
    sched::{self, Event},
    security,
    security::{Access, Credentials, FileMetadata, sandbox::SandboxId},
    sound,
    storage::{
        block::{self, BlockError},
        encrypted::{self, MappingError},
        partitions,
    },
    sync::{
        mutex::{Mutex, Rank},
        shared_mutex::SharedMutex,
        spinlock::SpinLock,
    },
    tty::{self, Discipline, ReadOutcome},
};

pub use contents::{MappedFile, map_file, open_program, write_changes};
use fences::Reach;
pub use fences::{ALL, add_fence, allow, cover, may_connect, remove_fence, swap};
pub use notices::Notices;
use notices::{Name, Watcher};
use open_files::{Facts, OpenCell, OpenFiles};
pub use points::RestorePoint;
use streams::{Numbered, Stream};
use ways::{Change, Way};

const MAX_SYMLINKS: usize = 40;
const MOST_DIRECTORY_NAMES: usize = 256;
const PATH_MAX: usize = 4096;
/// What `fcntl` can forbid for a file without a name.
pub const SEAL_SEALS: u32 = 0x1;
pub const SEAL_SHRINKING: u32 = 0x2;
pub const SEAL_GROWING: u32 = 0x4;
/// All writing, and new mappings that allow it.
pub const SEAL_WRITES: u32 = 0x8;
pub const SEAL_LATER_WRITES: u32 = 0x10;
/// Each file system in memory may use this part of it.
const MEMORY_SHARE: usize = 2;

static VFS: SharedMutex<Option<Vfs>> = SharedMutex::new(Rank::FileSystem, None);

/// An open file. Clones share it, with its position, flags, and lock. It closes
/// when the last one is dropped, so do not drop one inside `with_vfs`.
#[derive(Clone)]
pub struct File(Arc<Handle>);

enum Handle {
    Tree(Arc<OpenCell>),
    Special(Special, SpecialStatus),
}

struct SpecialStatus {
    flags: AtomicU32,
    /// What `stat` says, which nothing else has had.
    number: u64,
}

impl Handle {
    fn cell(&self) -> FsResult<&Arc<OpenCell>> {
        match self {
            Self::Tree(cell) => Ok(cell),
            Self::Special(..) => Err(VfsError::Invalid),
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let Self::Tree(cell) = self else {
            return;
        };
        let result = match look_to_change(|vfs| vfs.close_shared(cell)) {
            Some(result) => result,
            None => with_vfs(|vfs| vfs.close(cell)),
        };
        if let Err(err) = result {
            crate::println!("Cannot close a file: {}.", err);
        }
    }
}

/// Refers to an open file without keeping it open.
#[derive(Clone)]
pub struct WeakFile(Weak<Handle>);

impl WeakFile {
    pub fn upgrade(&self) -> Option<File> {
        self.0.upgrade().map(File)
    }

    pub fn is(&self, file: &File) -> bool {
        core::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&file.0))
    }
}

/// A path that starts at an open directory, or at the root. An absolute path
/// always starts at the root. An empty one means the open file itself.
#[derive(Clone, Copy)]
pub struct At<'a> {
    /// What `/` means, and where `..` ends, if it is not the root of the tree.
    pub root: Option<&'a File>,
    pub base: Option<&'a File>,
    pub path: &'a str,
}

impl<'a> From<&'a str> for At<'a> {
    fn from(path: &'a str) -> Self {
        Self {
            root: None,
            base: None,
            path,
        }
    }
}

/// A file or directory somewhere in the tree.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NodeRef {
    mount: usize,
    ino: Ino,
}

struct Mount {
    /// Tells it apart from all other mounts, also earlier ones. `add_mount` sets it.
    id: u32,
    volume: Volume,
    /// The directory that this mount hides, except for the root.
    covers: Option<NodeRef>,
    path: String,
    source: String,
    kind: &'static str,
    /// The part of the disk that it uses.
    device: Option<BlockDevice>,
    is_read_only: bool,
    /// Programs do not get the rights of their owner.
    ignores_setuid: bool,
    /// Nothing there can be started.
    forbids_programs: bool,
    /// What else was asked for, as `/proc/mounts` shows it.
    options: String,
    /// No path leads there any more. It goes away once nobody has a file open.
    is_detached: bool,
}

/// What `mount` can ask for.
#[derive(Clone, Copy, Debug, Default)]
pub struct MountOptions<'a> {
    pub is_read_only: bool,
    pub ignores_setuid: bool,
    pub forbids_programs: bool,
    /// For the volume, such as `uid=1000,umask=077`.
    pub data: &'a str,
}

enum Volume {
    Ext2(Box<Ext2Fs>),
    Fat(Box<Mutex<FatFs>>),
    /// Another system wrote it, and here it can only be read.
    Foreign(Box<Mutex<ForeignFs>>),
    Memory(Box<SharedMutex<MemFs>>),
    Firmware(Box<SharedMutex<EfiVars>>),
    Proc,
}

/// Result of a walk along a path.
struct Place {
    /// The directory that contains the last name.
    dir: NodeRef,
    /// Empty if the path ends with `/`, `.`, or `..` alone.
    name: String,
    /// What has that name, if anything.
    node: Option<NodeRef>,
    /// What the program may do in its sandbox with the directory, and with the file.
    dir_reach: Reach,
    reach: Reach,
    /// About what was found there.
    info: Option<NodeInfo>,
}

impl Place {
    /// A path that ends without a name.
    fn here(node: NodeRef, reach: Reach) -> Self {
        Self {
            info: None,
            dir: node,
            name: String::new(),
            node: Some(node),
            dir_reach: reach,
            reach,
        }
    }
}

struct OpenFile {
    object: Object,
    read: bool,
    write: bool,
    append: bool,
    /// Flags as in the `open` system call.
    flags: u32,
    offset: AtomicU64,
    /// Somebody who shares the file system reads or writes at the position and moves it.
    is_moving: AtomicBool,
    progress: ahead::Progress,
    lock: Option<LockKind>,
    /// Contents of a directory when reading it began, so that no name is skipped
    /// if others are removed meanwhile.
    entries: SpinLock<Option<Arc<Vec<DirectoryEntry>>>>,
    fifo: Option<Fifo>,
    /// The pipe or pseudoterminal. `OpenFiles::add` moves it to the facts.
    stream: Option<Stream>,
    /// Where it was found, for those who watch its directory.
    name: Option<Name>,
    /// It is below a layer, so nobody may change it through this.
    is_below: bool,
    /// For a console, how many sessions had ended on it.
    hangups: u32,
}

impl OpenFile {
    /// Whether this is a console, but was opened in a session that has ended.
    fn is_hung_up(&self) -> bool {
        self.hangups != self.object.hangups()
    }
}

/// What an open named pipe has besides the pipe.
#[derive(Clone, Copy)]
struct Fifo {
    node: NodeRef,
    /// If the other end was not open, how often it had been until then. When this
    /// changes, somebody has come.
    waits_since: Option<u64>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Object {
    Node(NodeRef, NodeKind),
    Pipe(usize),
    PtyMaster(usize),
    PtySlave(usize),
}

impl Object {
    /// What to wait for when an operation on it would block.
    fn event(self) -> Option<Event> {
        match self {
            Self::Pipe(index) => Some(Event::Pipe(index)),
            Self::PtyMaster(index) | Self::PtySlave(index) => Some(Event::Pty(index)),
            Self::Node(_, NodeKind::Device(kind)) => matches!(
                kind,
                DeviceKind::Console | DeviceKind::Virtual(_) | DeviceKind::Keyboard
            )
            .then_some(Event::Terminal),
            Self::Node(..) => None,
        }
    }

    fn terminal(self) -> Option<Terminal> {
        match self {
            Self::PtyMaster(index) | Self::PtySlave(index) => Some(Terminal::Pty(index)),
            Self::Node(_, NodeKind::Device(DeviceKind::Console)) => {
                Some(Terminal::Console(console::FIRST))
            }
            Self::Node(_, NodeKind::Device(DeviceKind::Virtual(number))) => {
                Some(Terminal::Console(number))
            }
            Self::Node(..) | Self::Pipe(_) => None,
        }
    }

    /// How many sessions have ended on this, if it is a console.
    fn hangups(self) -> u32 {
        match self.terminal() {
            Some(Terminal::Console(number)) => tty::hangups(number),
            _ => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockKind {
    Shared,
    Exclusive,
}

/// Terminal that `/dev/tty` means for a process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Terminal {
    /// By its number from 0.
    Console(usize),
    Pty(usize),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOptions {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub exclusive: bool,
    pub truncate: bool,
    pub append: bool,
    pub directory: bool,
    pub no_follow: bool,
    /// Only to have a place for paths, or to ask about the file.
    pub is_only_path: bool,
    /// Kept for `status_flags`.
    pub flags: u32,
    pub mode: u16,
    pub terminal: Option<Terminal>,
    /// Do not wait for the other end of a named pipe.
    pub is_nonblocking: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub device: u64,
    pub info: NodeInfo,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PollReady {
    pub read: bool,
    pub write: bool,
    pub error: bool,
    pub hangup: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FdRights {
    pub read: bool,
    pub write: bool,
}

/// New times of a file: the current time, which everybody may set who may write
/// to it, or others, which only the owner may set.
#[derive(Clone, Copy, Debug)]
pub enum SetTimes {
    Now,
    To(NewTimes),
}

/// What a program wants to change about a file besides its contents. The numbers of the owner and of
/// the group are `u32::MAX` if they should stay.
#[derive(Clone, Copy)]
enum SetAttributes {
    Mode(u16),
    Owner(u32, u32),
    Times(SetTimes),
}

impl SetAttributes {
    /// What those who watch the file are told.
    fn notice(self) -> u32 {
        match self {
            // As on Linux, one time alone looks like reading or writing.
            Self::Times(SetTimes::To(NewTimes { atime: None, .. })) => notices::MODIFY,
            Self::Times(SetTimes::To(NewTimes { mtime: None, .. })) => notices::ACCESS,
            _ => notices::ATTRIB,
        }
    }
}

/// What the file gets.
#[derive(Clone, Copy, Default)]
struct Attributes {
    mode: Option<u16>,
    owner: Option<(u32, u32)>,
    times: Option<NewTimes>,
}

pub struct Vfs {
    mounts: Vec<Option<Mount>>,
    root: NodeRef,
    /// The names that directories had when somebody last asked. They can be wrong.
    directory_names: SpinLock<BTreeMap<NodeRef, Arc<str>>>,
    open: OpenFiles,
    /// The pipes that have a name and are open.
    fifos: Vec<(NodeRef, Numbered)>,
    ptys: Vec<Option<Arc<Mutex<Pty>>>>,
    records: Records<NodeRef>,
    /// The files that are mapped into the memory of programs.
    uses: SpinLock<BTreeMap<NodeRef, contents::Uses>>,
    next_mount_id: u32,
    /// What programs watch.
    watchers: BTreeMap<NodeRef, Vec<Watcher>>,
    /// Connects the two notices of a move.
    last_cookie: u32,
    /// What may no longer happen to files in memory that have no name.
    seals: BTreeMap<NodeRef, u32>,
    /// The directory of these files. No path leads there.
    nameless: Option<NodeRef>,
    /// The rules of all sandboxes.
    fences: BTreeMap<SandboxId, fences::Fence>,
    layers: Vec<Option<layers::Layer>>,
    points: Vec<points::Point>,
    /// The number of the last restore point.
    last_point: u32,
    /// What the operation that just failed needs first.
    wanted: Option<layers::Wanted>,
    /// What must be dropped after the lock is free again.
    unused: Vec<Arc<process::Memory>>,
    /// Files that nobody has any more, but that still have their space.
    dead: Vec<contents::Dead>,
}

/// Calls a method of the filesystem, or returns `$proc` for `/proc`. `$lock` says how what is in
/// memory is needed: `share` to look at it, and `lock` to change it.
macro_rules! volume {
    ($self:expr, $lock:ident $fs:ident => $call:expr, $proc:expr) => {
        match $self {
            Volume::Ext2($fs) => $call,
            Volume::Fat(fs) => {
                let $fs = &mut *fs.lock();
                $call
            }
            Volume::Foreign(fs) => {
                let $fs = &mut *fs.lock();
                $call
            }
            Volume::Memory(fs) => {
                #[allow(unused_mut)]
                let mut $fs = fs.$lock();
                $call
            }
            Volume::Firmware(fs) => {
                #[allow(unused_mut)]
                let mut $fs = fs.$lock();
                $call
            }
            Volume::Proc => $proc,
        }
    };
}

impl Volume {
    fn root(&self) -> Ino {
        volume!(self, share fs => fs.root(), procfs::root())
    }

    fn info(&self, ino: Ino) -> FsResult<NodeInfo> {
        volume!(self, share fs => fs.info(ino), procfs::info(ino))
    }

    fn rights(&self, ino: Ino) -> FsResult<NodeRights> {
        match self {
            Self::Ext2(fs) => fs.rights(ino),
            _ => self.info(ino).map(|info| info.rights()),
        }
    }

    fn lookup(&self, directory: Ino, name: &str) -> FsResult<Option<Ino>> {
        volume!(self, share fs => fs.lookup(directory, name), procfs::lookup(directory, name))
    }

    fn list(&self, directory: Ino) -> FsResult<Vec<DirectoryEntry>> {
        volume!(self, share fs => fs.list(directory), procfs::list(directory))
    }

    fn read(&self, ino: Ino, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        volume!(self, share fs => fs.read(ino, offset, output), {
            let _ = (offset, output);
            Err(VfsError::IsText(ino))
        })
    }

    /// Calls `then` with how much was written. On volumes that several threads can change, that is
    /// before others can see a new size.
    fn write(
        &self,
        ino: Ino,
        offset: u64,
        input: &[u8],
        then: impl FnOnce(usize),
    ) -> FsResult<usize> {
        let count = match self {
            Self::Ext2(fs) => return fs.write_and(ino, offset, input, then),
            Self::Fat(fs) => fs.lock().write(ino, offset, input)?,
            Self::Memory(fs) => fs.lock().write(ino, offset, input)?,
            Self::Firmware(fs) => fs.lock().write(ino, offset, input)?,
            Self::Foreign(_) | Self::Proc => return Err(VfsError::ReadOnly),
        };
        then(count);
        Ok(count)
    }

    fn set_size(&self, ino: Ino, size: u64) -> FsResult<()> {
        volume!(self, lock fs => fs.set_size(ino, size), Err(VfsError::ReadOnly))
    }

    fn allocate(&self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        volume!(self, lock fs => fs.allocate(ino, start, end), Err(VfsError::ReadOnly))
    }

    fn punch(&self, ino: Ino, start: u64, end: u64) -> FsResult<u64> {
        volume!(self, lock fs => fs.punch(ino, start, end), Err(VfsError::ReadOnly))
    }

    fn extent(&self, ino: Ino, offset: u64) -> FsResult<(bool, u64)> {
        volume!(self, share fs => fs.extent(ino, offset), Ok((true, u64::MAX)))
    }

    fn create(&self, directory: Ino, name: &str, node: &NewNode) -> FsResult<Ino> {
        volume!(self, lock fs => fs.create(directory, name, node), Err(VfsError::ReadOnly))
    }

    fn read_link(&self, ino: Ino) -> FsResult<Vec<u8>> {
        volume!(self, share fs => fs.read_link(ino), procfs::read_link(ino))
    }

    fn open_place(&self, ino: Ino) -> FsResult<Option<OpenPlace>> {
        match self {
            Self::Proc => procfs::open_place(ino),
            _ => Ok(None),
        }
    }

    fn leads_to_program(&self, ino: Ino) -> bool {
        matches!(self, Self::Proc) && procfs::leads_to_program(ino)
    }

    fn link(&self, directory: Ino, name: &str, ino: Ino) -> FsResult<()> {
        volume!(self, lock fs => fs.link(directory, name, ino), Err(VfsError::ReadOnly))
    }

    /// Whether a path can go through this name, and lead elsewhere when that changes.
    fn is_on_way(&self, directory: Ino, name: &str) -> bool {
        let kind = |ino| self.rights(ino).map(|rights| rights.kind);
        match self.lookup(directory, name).map(|ino| ino.map(kind)) {
            Ok(Some(Ok(kind))) => matches!(kind, NodeKind::Directory | NodeKind::Symlink),
            Ok(None) => false,
            Ok(Some(Err(_))) | Err(_) => true,
        }
    }

    /// The same for a change of rights.
    fn is_directory(&self, ino: Ino) -> bool {
        self.rights(ino)
            .map_or(true, |rights| rights.kind == NodeKind::Directory)
    }

    /// Whether names only change through the methods here.
    fn is_steady(&self) -> bool {
        !matches!(self, Self::Proc)
    }

    fn unlink(&self, directory: Ino, name: &str) -> FsResult<()> {
        let _change = self.is_on_way(directory, name).then(Change::begin);
        volume!(self, lock fs => fs.unlink(directory, name), Err(VfsError::ReadOnly))
    }

    fn remove_directory(&self, directory: Ino, name: &str) -> FsResult<()> {
        let _change = Change::begin();
        volume!(self, lock fs => fs.remove_directory(directory, name), Err(VfsError::ReadOnly))
    }

    fn rename(&self, from: (Ino, &str), to: (Ino, &str)) -> FsResult<()> {
        let is_on_way = self.is_on_way(from.0, from.1) || self.is_on_way(to.0, to.1);
        let _change = is_on_way.then(Change::begin);
        volume!(self, lock fs => fs.rename(from.0, from.1, to.0, to.1), Err(VfsError::ReadOnly))
    }

    fn set_mode(&self, ino: Ino, mode: u16) -> FsResult<()> {
        let _change = self.is_directory(ino).then(Change::begin);
        volume!(self, lock fs => fs.set_mode(ino, mode), Err(VfsError::ReadOnly))
    }

    fn set_owner(&self, ino: Ino, owner: u32, group: u32) -> FsResult<()> {
        let _change = self.is_directory(ino).then(Change::begin);
        volume!(self, lock fs => fs.set_owner(ino, owner, group), Err(VfsError::ReadOnly))
    }

    fn set_times(&self, ino: Ino, times: NewTimes) -> FsResult<()> {
        volume!(self, lock fs => fs.set_times(ino, times), Err(VfsError::ReadOnly))
    }

    /// Returns false if the file is gone.
    fn retain(&self, ino: Ino) -> bool {
        match self {
            Self::Ext2(fs) => return fs.retain(ino),
            Self::Fat(fs) => fs.lock().retain(ino),
            Self::Foreign(fs) => fs.lock().retain(ino),
            Self::Memory(fs) => return fs.share().retain(ino),
            Self::Firmware(fs) => return fs.share().retain(ino),
            Self::Proc => {}
        }
        true
    }

    fn release(&self, ino: Ino) -> FsResult<()> {
        if let Self::Memory(fs) = self
            && fs.share().release_if_kept(ino)?
        {
            return Ok(());
        }
        volume!(self, lock fs => fs.release(ino), Ok(()))
    }

    fn is_in_use(&self) -> bool {
        volume!(self, share fs => fs.is_in_use(), false)
    }

    fn stats(&self) -> VolumeStats {
        volume!(self, share fs => fs.stats(), procfs::stats())
    }

    /// The files that were deleted since the last call. With ext2, they still have their space, and
    /// `bury_dead` frees it.
    fn take_deleted(&self) -> Vec<Ino> {
        match self {
            Self::Ext2(_) | Self::Proc => Vec::new(),
            Self::Fat(fs) => fs.lock().take_deleted(),
            Self::Foreign(fs) => fs.lock().take_deleted(),
            Self::Memory(fs) if fs.share().deleted.is_empty() => Vec::new(),
            Self::Memory(fs) => fs.lock().take_deleted(),
            Self::Firmware(fs) => fs.lock().take_deleted(),
        }
    }

    fn sync(&mut self, clean: bool) -> FsResult<()> {
        match self {
            Self::Ext2(fs) => fs.sync(clean),
            Self::Fat(fs) => fs.lock().sync(clean),
            Self::Foreign(_) | Self::Memory(_) | Self::Firmware(_) | Self::Proc => Ok(()),
        }
    }
}

impl Vfs {
    fn new() -> Self {
        let mut vfs = Self {
            mounts: Vec::new(),
            root: NodeRef { mount: 0, ino: 0 },
            open: OpenFiles::new(),
            fifos: Vec::new(),
            records: Records::new(),
            uses: SpinLock::new(BTreeMap::new()),
            next_mount_id: 0,
            directory_names: SpinLock::new(BTreeMap::new()),
            watchers: BTreeMap::new(),
            last_cookie: 0,
            seals: BTreeMap::new(),
            nameless: None,
            fences: BTreeMap::new(),
            layers: Vec::new(),
            points: Vec::new(),
            last_point: 0,
            wanted: None,
            unused: Vec::new(),
            dead: Vec::new(),
            ptys: Vec::new(),
        };
        vfs.root = vfs.add_mount(memory_mount("rootfs", 0o755));
        vfs
    }

    // Mounts

    fn mount_ref(&self, mount: usize) -> FsResult<&Mount> {
        self.mounts
            .get(mount)
            .and_then(Option::as_ref)
            .ok_or(VfsError::NotFound)
    }

    fn volume(&self, node: NodeRef) -> FsResult<&Volume> {
        if self.is_layer(node) {
            return Err(VfsError::Invalid);
        }
        Ok(&self.mount_ref(node.mount)?.volume)
    }

    fn volume_mut(&mut self, node: NodeRef) -> FsResult<&mut Volume> {
        self.mounts
            .get_mut(node.mount)
            .and_then(Option::as_mut)
            .map(|mount| &mut mount.volume)
            .ok_or(VfsError::NotFound)
    }

    /// The same for something that changes what is on the volume.
    fn volume_to_change(&self, node: NodeRef) -> FsResult<&Volume> {
        match self.mount_ref(node.mount)?.is_read_only {
            true => Err(VfsError::ReadOnly),
            false => self.volume(node),
        }
    }

    fn add_mount(&mut self, mut mount: Mount) -> NodeRef {
        let _change = Change::begin();
        mount.id = self.next_mount_id;
        self.next_mount_id += 1;
        let ino = mount.volume.root();
        let index = put(&mut self.mounts, mount);
        NodeRef { mount: index, ino }
    }

    /// The root directory of what is mounted on a directory, if anything.
    fn mounted_on(&self, mut node: NodeRef) -> NodeRef {
        while let Some((index, mount)) = self
            .mounts
            .iter()
            .enumerate()
            .filter_map(|(index, mount)| Some((index, mount.as_ref()?)))
            .find(|(_, mount)| mount.covers == Some(node))
        {
            node = NodeRef {
                mount: index,
                ino: mount.volume.root(),
            };
        }
        node
    }

    fn is_mount_root(&self, node: NodeRef) -> bool {
        self.mount_ref(node.mount)
            .is_ok_and(|mount| mount.volume.root() == node.ino)
    }

    /// Replaces the root, and moves what is mounted on it to the new one.
    fn mount_as_root(&mut self, mount: Mount) {
        let old = self.root;
        self.root = self.add_mount(mount);
        for index in 0..self.mounts.len() {
            let path = match &self.mounts[index] {
                Some(mount) if mount.covers.is_some_and(|node| node.mount == old.mount) => {
                    mount.path.clone()
                }
                _ => continue,
            };
            let covers = self
                .ensure_directory(&path)
                .and_then(|()| self.find(path.as_str().into(), true, Credentials::root()));
            if let Err(err) = covers {
                crate::println!("VFS: cannot mount {} again: {}.", path, err);
            }
            let _change = Change::begin();
            if let Some(mount) = self.mounts[index].as_mut() {
                mount.covers = covers.ok();
            }
        }
        if old != self.root && self.volume(old).is_ok_and(|volume| !volume.is_in_use()) {
            self.remove_mount(old.mount);
        }
    }

    fn mount(&mut self, target: At, mut mount: Mount) -> FsResult<()> {
        let node = self.find(target, true, Credentials::root())?;
        if node == self.root {
            return Err(VfsError::Busy);
        }
        mount.path = self.directory_path(node, self.root, Credentials::root())?;
        mount.covers = Some(node);
        self.add_mount(mount);
        Ok(())
    }

    /// Two mounts of the same part of a disk would destroy it.
    fn check_device_unused(&self, device: BlockDevice) -> FsResult<()> {
        let end = device.start_sector + device.sector_count;
        let is_used = self.mounts.iter().flatten().any(|mount| {
            mount.device.is_some_and(|other| {
                device.disk == other.disk
                    && device.start_sector < other.start_sector + other.sector_count
                    && other.start_sector < end
            })
        });
        if is_used || encrypted::uses(device) {
            return Err(VfsError::Busy);
        }
        Ok(())
    }

    /// With `detaches`, files that are open stay so.
    fn unmount(&mut self, target: At, detaches: bool) -> FsResult<()> {
        let node = self.find(target, true, Credentials::root())?;
        if !self.is_mount_root(node) {
            return Err(VfsError::Invalid);
        }
        let contains_mount = self.mounts.iter().flatten().any(|mount| {
            mount
                .covers
                .is_some_and(|covers| covers.mount == node.mount)
        });
        let is_in_use = self.volume(node)?.is_in_use();
        if node == self.root || contains_mount || is_in_use && !detaches {
            return Err(VfsError::Busy);
        }
        if is_in_use && let Some(mount) = &mut self.mounts[node.mount] {
            let _change = Change::begin();
            mount.covers = None;
            mount.is_detached = true;
            saving::note_detached();
            return Ok(());
        }
        self.close_mount(node.mount)
    }

    /// Saves what is on a volume that nobody uses, and forgets it.
    fn close_mount(&mut self, index: usize) -> FsResult<()> {
        let Some(mount) = &self.mounts[index] else {
            return Ok(());
        };
        // What was not saved before a disk was unplugged is lost.
        if mount.device.is_none_or(|device| device.disk().is_ok()) {
            self.write_back_all(Some(index))?;
            if let Some(mount) = &mut self.mounts[index] {
                mount.volume.sync(true)?;
            }
        }
        self.remove_mount(index);
        Ok(())
    }

    /// Closes the volumes to which no path leads, and that nobody uses any more.
    fn close_detached(&mut self) {
        for index in 0..self.mounts.len() {
            let is_over = |mount: &Mount| mount.is_detached && !mount.volume.is_in_use();
            let is_over = self.mounts[index].as_ref().is_some_and(is_over);
            if is_over && !self.is_saving(Some(index)) && self.close_mount(index).is_err() {
                // There is nobody whom this could help.
                self.remove_mount(index);
            }
        }
    }

    fn remove_mount(&mut self, index: usize) {
        let _change = Change::begin();
        if let Some(mount) = self.mounts[index].take() {
            page_cache::remove_volume(mount.id);
            self.end_watches_of_mount(index);
        }
    }

    fn sync(&mut self, clean: bool) -> FsResult<()> {
        let mut result = self.write_back_all(None);
        for mount in self.mounts.iter_mut().flatten() {
            result = result.and(mount.volume.sync(clean));
        }
        result
    }

    fn mounts_text(&self, list: MountList) -> String {
        let mut text = String::new();
        let is_root = |(_, mount): &(usize, &Mount)| mount.covers.is_none();
        let mounts = || {
            let mounts = self.mounts.iter().enumerate();
            let nameless = self.nameless.map(|node| node.mount);
            mounts
                .filter(move |(index, _)| Some(*index) != nameless)
                .filter_map(|(index, mount)| Some((index, mount.as_ref()?)))
                .filter(|(_, mount)| !mount.is_detached)
        };
        for (index, mount) in mounts()
            .filter(is_root)
            .chain(mounts().filter(|mount| !is_root(mount)))
        {
            let Mount {
                source, path, kind, ..
            } = mount;
            // A space would end the field.
            let path = path.replace('\\', "\\134").replace(' ', "\\040");
            let access = if mount.is_read_only { "ro" } else { "rw" };
            let mut options = String::from(access);
            for (name, is_set) in [
                ("nosuid", mount.ignores_setuid),
                ("noexec", mount.forbids_programs),
            ] {
                if is_set {
                    options = options + "," + name;
                }
            }
            let own = match &*mount.options {
                "" => String::from(access),
                own => format!("{access},{own}"),
            };
            text += &match list {
                MountList::Short if mount.options.is_empty() => {
                    format!("{source} {path} {kind} {options} 0 0\n")
                }
                MountList::Short => {
                    format!("{source} {path} {kind} {options},{} 0 0\n", mount.options)
                }
                MountList::Full => {
                    // The number of the mount is also that of its device.
                    let number = index + 1;
                    let parent = mount.covers.map_or(0, |below| below.mount as usize + 1);
                    format!(
                        "{number} {parent} 0:{number} / {path} {options} - {kind} {source} {own}\n"
                    )
                }
            };
        }
        text
    }

    // Paths

    /// Follows a path. The last name does not have to exist.
    fn walk(&self, at: At, follow_last: bool, user: Credentials) -> FsResult<Place> {
        if at.path.len() >= PATH_MAX {
            return Err(VfsError::NameTooLong);
        }
        let root = match at.root {
            Some(root) => self.open_node(root)?,
            None => self.root,
        };
        let fences = self.fences(user)?;
        let mut here = match at.base {
            _ if at.path.starts_with('/') => root,
            Some(base) if at.path.is_empty() => {
                let node = self.open_node(base)?;
                let node = match self.info(node)?.is_dir() {
                    true => self.inside(&fences, node)?,
                    false => node,
                };
                let reach = self.reach_of_open(&fences, base)?;
                if !reach.is_visible() {
                    return Err(VfsError::NotFound);
                }
                return Ok(Place::here(node, reach));
            }
            Some(base) => self.inside(&fences, self.open_node(base)?)?,
            None => self.root,
        };
        let mut reach = self.reach(&fences, here)?;
        let mut rest = Names::new(at.path);
        // What is known already about the directory.
        let mut here_rights = None;
        // What somebody sees in a sandbox depends on more than the path.
        let mut way = match fences.is_empty() {
            true => Way::split(here, root, at.path),
            false => None,
        };
        if let Some((known, name)) = &way
            && let Some((end, rights)) = known.end(&user)
        {
            here = end;
            here_rights = Some(rights);
            rest = Names::new(name);
            way = None;
        }
        let mut wants_dir = must_be_directory(at.path);
        let mut links = 0;
        while let Some(name) = rest.next() {
            if !reach.is_visible() {
                return Err(VfsError::NotFound);
            }
            let rights = here_rights.take().map_or_else(|| self.rights(here), Ok)?;
            if rights.kind != NodeKind::Directory {
                return Err(VfsError::NotDirectory);
            }
            if !rights.metadata.can_access(user, Access::Execute) {
                return Err(VfsError::PermissionDenied);
            }
            if let Some((way, _)) = &mut way {
                let is_steady = self.volume(here).is_ok_and(Volume::is_steady);
                way.pass(&user, &rights, is_steady);
            }
            if name == ".." {
                if here != root {
                    here = self.parent_for(&fences, here)?;
                    reach = self.reach(&fences, here)?;
                }
                continue;
            }
            if name.len() > NAME_MAX {
                return Err(VfsError::NameTooLong);
            }
            let is_last = rest.is_empty();
            // The last name can also be that of the target of a link.
            if is_last
                && matches!(name, Cow::Borrowed(_))
                && let Some((way, _)) = way.take()
            {
                way.keep(here, rights);
            }
            let (node, found_reach) = if fences.is_empty() {
                let found = self.lookup(here, &name)?;
                (found.map(|node| self.mounted_on(node)), reach)
            } else {
                let child = self.child(&fences, here, &name)?;
                let reach = self.reach_in(&fences, (here, reach), &name, child)?;
                (child.map(|child| child.node), reach)
            };
            if !found_reach.is_visible() {
                return Err(VfsError::NotFound);
            }
            // The rest only matters at the end.
            let mut info = None;
            let rights = match node {
                Some(node) if is_last => Some(info.insert(self.info(node)?).rights()),
                Some(node) => Some(self.rights(node)?),
                None if is_last => None,
                None => return Err(VfsError::NotFound),
            };
            if let (Some(node), Some(rights)) = (node, rights)
                && rights.kind == NodeKind::Symlink
                && (!is_last || follow_last)
            {
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(VfsError::TooManySymlinks);
                }
                if let Some(place) = self.volume(node)?.open_place(node.ino)? {
                    if is_last && matches!(place, OpenPlace::Descriptor(..)) {
                        return Err(VfsError::IsOpen(place));
                    }
                    here = place.with_file(|file| {
                        file.map_or(Ok(self.root), |file| self.open_node(file))
                    })??;
                    here = self.inside(&fences, here)?;
                    reach = self.reach(&fences, here)?;
                    continue;
                }
                let target = self.target(node, root, user)?;
                let target = str::from_utf8(&target).map_err(|_| VfsError::Utf8)?;
                if target.is_empty() {
                    return Err(VfsError::NotFound);
                }
                if target.starts_with('/') {
                    here = root;
                    reach = self.reach(&fences, here)?;
                }
                wants_dir |= is_last && must_be_directory(target);
                rest.follow(target)?;
                continue;
            }
            if is_last {
                if wants_dir && info.is_some_and(|info| !info.is_dir()) {
                    return Err(VfsError::NotDirectory);
                }
                return Ok(Place {
                    dir: here,
                    name: name.into_owned(),
                    node,
                    dir_reach: reach,
                    reach: found_reach,
                    info,
                });
            }
            here = node.ok_or(VfsError::NotFound)?;
            here_rights = rights;
            reach = found_reach;
        }
        if !reach.is_visible() {
            return Err(VfsError::NotFound);
        }
        if !self.info(here)?.is_dir() {
            return Err(VfsError::NotDirectory);
        }
        Ok(Place::here(here, reach))
    }

    fn parent(&self, mut node: NodeRef) -> FsResult<NodeRef> {
        loop {
            match self.above_in_layer(node)? {
                Some(Ok(above)) => return Ok(above),
                Some(Err(below)) => node = below,
                None if !self.is_mount_root(node) => break,
                None => match self.mount_ref(node.mount)?.covers {
                    Some(covers) => node = covers,
                    None => return Ok(node),
                },
            }
        }
        let ino = self
            .volume(node)?
            .lookup(node.ino, "..")?
            .ok_or(VfsError::NotFound)?;
        Ok(NodeRef { ino, ..node })
    }

    /// Finds an existing file.
    fn find(&self, at: At, follow: bool, user: Credentials) -> FsResult<NodeRef> {
        self.walk(at, follow, user)?.node.ok_or(VfsError::NotFound)
    }

    /// Where a symbolic link leads for a program with this root.
    fn target(&self, link: NodeRef, root: NodeRef, user: Credentials) -> FsResult<Vec<u8>> {
        let volume = self.volume(link)?;
        let target = volume.read_link(link.ino)?;
        if root == self.root || !volume.leads_to_program(link.ino) {
            return Ok(target);
        }
        let path = String::from_utf8(target).map_err(|_| VfsError::Utf8)?;
        Ok(self.seen_from(root, path, user).into_bytes())
    }

    /// What a program with this root calls something. What it cannot reach keeps its path.
    fn seen_from(&self, root: NodeRef, path: String, user: Credentials) -> String {
        if root == self.root {
            return path;
        }
        let Ok(above) = self.directory_path(root, self.root, user) else {
            return path;
        };
        match path.strip_prefix(&above) {
            Some("") => String::from("/"),
            Some(rest) if rest.starts_with('/') => String::from(rest),
            _ => path,
        }
    }

    /// The same as `name_in`, which often has to read the whole directory above. So this first tries
    /// the name from the last time.
    fn name_of_directory(&self, parent: NodeRef, node: NodeRef) -> FsResult<String> {
        if self.is_layer(node) {
            return self.name_in(parent, node);
        }
        let known = self.directory_names.lock().get(&node).cloned();
        if let Some(name) = known
            && self.lookup(parent, &name)? == Some(node)
        {
            return Ok(String::from(&*name));
        }
        let name = self.name_in(parent, node)?;
        let mut names = self.directory_names.lock();
        let old = (names.len() >= MOST_DIRECTORY_NAMES).then(|| core::mem::take(&mut *names));
        let replaced = names.insert(node, Arc::from(&*name));
        drop(names);
        drop((old, replaced));
        Ok(name)
    }

    /// The present path of a directory below `root`, even if it was renamed.
    fn directory_path(
        &self,
        mut node: NodeRef,
        root: NodeRef,
        user: Credentials,
    ) -> FsResult<String> {
        let fences = self.fences(user)?;
        let mut names = Vec::new();
        while node != root {
            if node == self.root {
                return Err(VfsError::NotFound);
            }
            let mut inner = fences.step_out(self, node);
            while self.is_mount_root(inner) {
                inner = self
                    .mount_ref(inner.mount)?
                    .covers
                    .ok_or(VfsError::NotFound)?;
            }
            let parent = self.parent(inner)?;
            names.push(self.name_of_directory(parent, inner)?);
            node = parent;
        }
        let mut path = String::new();
        for name in names.iter().rev() {
            path.push('/');
            path.push_str(name);
        }
        if path.is_empty() {
            path.push('/');
        }
        Ok(path)
    }

    // Changes to directories

    fn check_new_name(&self, place: &Place, user: Credentials) -> FsResult<FileMetadata> {
        if place.node.is_some() {
            return Err(VfsError::AlreadyExists);
        }
        if !place.dir_reach.allows(fences::WRITE) || !place.reach.allows(fences::WRITE) {
            return Err(VfsError::ReadOnly);
        }
        let dir = self.info(place.dir)?;
        if dir.links == 0 {
            // It was removed while somebody works in it.
            return Err(VfsError::NotFound);
        }
        if !dir.metadata.can_change_directory(user) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(dir.metadata)
    }

    /// Whether a file may be removed from its directory. Returns the file.
    fn check_removal(&self, place: &Place, user: Credentials) -> FsResult<(NodeRef, NodeInfo)> {
        let node = place.node.ok_or(VfsError::NotFound)?;
        if place.name.is_empty() || self.is_mount_root(node) {
            return Err(VfsError::Busy);
        }
        if !place.dir_reach.allows(fences::WRITE) {
            return Err(VfsError::ReadOnly);
        }
        if self.is_fixed(&self.fences(user)?, place) {
            return Err(VfsError::Busy);
        }
        let info = self.info(node)?;
        let dir = self.info(place.dir)?;
        if !dir.metadata.can_change_directory(user) {
            return Err(VfsError::PermissionDenied);
        }
        if !dir.metadata.can_remove(&info.metadata, user) {
            return Err(VfsError::NotOwner);
        }
        Ok((node, info))
    }

    /// What a user gets who creates something.
    fn plan_new<'a>(
        &self,
        place: &Place,
        content: NewContent<'a>,
        mode: u16,
        user: Credentials,
    ) -> FsResult<NewNode<'a>> {
        let dir = self.check_new_name(place, user)?;
        if self.room(place.dir) == 0 {
            return Err(VfsError::NoSpace);
        }
        let is_dir = matches!(content, NewContent::Directory);
        let (group, mode) = dir.for_new(user, mode & 0o7777, is_dir);
        Ok(NewNode {
            content,
            owner: user.euid,
            group,
            mode,
        })
    }

    fn create_at(
        &mut self,
        place: &Place,
        content: NewContent,
        mode: u16,
        user: Credentials,
    ) -> FsResult<NodeRef> {
        let is_dir = matches!(content, NewContent::Directory);
        let node = self.plan_new(place, content, mode, user)?;
        let made = self.make(place.dir, &place.name, &node)?;
        let kind = if is_dir { notices::IS_DIR } else { 0 };
        self.tell(place.dir, notices::CREATE | kind, 0, &place.name);
        Ok(made)
    }

    /// Where something new will be.
    fn find_new(&self, at: At, content: &NewContent, user: Credentials) -> FsResult<Place> {
        let place = self.walk(at, false, user)?;
        if place.node.is_none()
            && must_be_directory(at.path)
            && !matches!(content, NewContent::Directory)
        {
            return Err(VfsError::NotFound);
        }
        Ok(place)
    }

    fn create(
        &mut self,
        at: At,
        content: NewContent,
        mode: u16,
        user: Credentials,
    ) -> FsResult<()> {
        let place = self.find_new(at, &content, user)?;
        self.create_at(&place, content, mode, user).map(|_| ())
    }

    fn unlink(&mut self, at: At, user: Credentials) -> FsResult<()> {
        let place = self.walk(at, false, user)?;
        let (node, _) = self.check_removal(&place, user)?;
        self.remove_name(place.dir, &place.name)?;
        self.tell(node, notices::ATTRIB, 0, "");
        self.forget_deleted();
        self.tell(place.dir, notices::DELETE, 0, &place.name);
        Ok(())
    }

    fn remove_directory(&mut self, at: At, user: Credentials) -> FsResult<()> {
        if ends_with_dot(at.path) {
            return Err(VfsError::Invalid);
        }
        let place = self.walk(at, false, user)?;
        self.check_removal(&place, user)?;
        self.remove_empty(place.dir, &place.name)?;
        self.forget_deleted();
        let what = notices::DELETE | notices::IS_DIR;
        self.tell(place.dir, what, 0, &place.name);
        Ok(())
    }

    /// Where something is now, and where it will be.
    fn find_move(&self, from: At, to: At, user: Credentials) -> FsResult<(Place, Place)> {
        if ends_with_dot(from.path) || ends_with_dot(to.path) {
            return Err(VfsError::Busy);
        }
        Ok((self.walk(from, false, user)?, self.walk(to, false, user)?))
    }

    /// Whether a user may give something another name. Returns the file.
    fn check_move(
        &self,
        from: &Place,
        to: &Place,
        to_must_be_dir: bool,
        may_replace: bool,
        user: Credentials,
    ) -> FsResult<(NodeRef, NodeInfo)> {
        let to_must_be_dir = to_must_be_dir && to.node.is_none();
        let (moved, info) = self.check_removal(from, user)?;
        if to_must_be_dir && !info.is_dir() {
            return Err(VfsError::NotDirectory);
        }
        if to.name.is_empty() {
            return Err(VfsError::Busy);
        }
        if to.node.is_some() {
            if !may_replace {
                return Err(VfsError::AlreadyExists);
            }
            self.check_removal(to, user)?;
        } else {
            self.check_new_name(to, user)?;
        }
        if from.dir.mount != to.dir.mount || !from.reach.covers(to.dir_reach) {
            return Err(VfsError::CrossDevice);
        }
        if info.is_dir() && from.dir != to.dir {
            // Its entry `..` changes.
            if !info.metadata.can_access(user, Access::Write) {
                return Err(VfsError::PermissionDenied);
            }
            let mut above = to.dir;
            loop {
                if above == moved {
                    return Err(VfsError::Invalid);
                }
                let next = self.parent(above)?;
                if next == above {
                    break;
                }
                above = next;
            }
        }
        Ok((moved, info))
    }

    fn rename(&mut self, old: At, new: At, may_replace: bool, user: Credentials) -> FsResult<()> {
        let (from, to) = self.find_move(old, new, user)?;
        let must_be_dir = must_be_directory(new.path);
        let (moved, info) = self.check_move(&from, &to, must_be_dir, may_replace, user)?;
        self.own(old, Name::of(&from).as_ref(), moved, true)?;
        self.move_name((from.dir, &from.name), (to.dir, &to.name))?;
        // Two names of one file stay as they are.
        if to.node != Some(moved) {
            self.tell_move(moved, info.is_dir(), &from, &to);
        }
        Ok(())
    }

    /// Whether a user may give a file one more name.
    fn check_link(
        &self,
        (old, old_name, old_reach): (NodeRef, Option<&Name>, Reach),
        place: &Place,
        must_be_dir: bool,
        user: Credentials,
    ) -> FsResult<()> {
        // Names in a layer are all on one volume, also if this file is not there yet.
        let old_mount = match old_name {
            Some(name) if self.is_layer(name.dir) => name.dir.mount,
            _ => old.mount,
        };
        self.check_new_name(place, user)?;
        if must_be_dir {
            return Err(VfsError::NotFound);
        }
        if old_mount != place.dir.mount || !old_reach.covers(place.dir_reach) {
            return Err(VfsError::CrossDevice);
        }
        // Nobody may keep a setuid program or a secret file of somebody else
        // alive under another name.
        let info = self.info(old)?;
        let is_own = user.is_superuser() || user.euid == info.metadata.owner;
        let is_harmless = info.kind == NodeKind::File
            && info.metadata.without_privileges() == info.metadata.mode.0
            && info.metadata.can_access(user, Access::Read)
            && info.metadata.can_access(user, Access::Write);
        if !is_own && !is_harmless {
            return Err(VfsError::NotOwner);
        }
        if info.is_dir() {
            return Err(VfsError::NotOwner);
        }
        Ok(())
    }

    fn link(&mut self, old: At, new: At, follow: bool, user: Credentials) -> FsResult<()> {
        let old_path = old;
        let (old, old_name, old_reach) = self.find_named(old, follow, user)?;
        let place = self.walk(new, false, user)?;
        let known = (old, old_name.as_ref(), old_reach);
        self.check_link(known, &place, must_be_directory(new.path), user)?;
        self.own(old_path, old_name.as_ref(), old, true)?;
        if let Some(name) = &old_name {
            self.keep_file(name.dir, old)?;
        }
        self.add_name(place.dir, &place.name, old)?;
        self.tell(old, notices::ATTRIB, 0, "");
        self.tell(place.dir, notices::CREATE, 0, &place.name);
        Ok(())
    }

    // Owner, mode, and times

    /// What a user changes about a file.
    fn plan_attributes(
        &self,
        node: NodeRef,
        wanted: SetAttributes,
        user: Credentials,
    ) -> FsResult<Attributes> {
        let info = self.info(node)?;
        let old = info.metadata;
        let times = match wanted {
            SetAttributes::Mode(mode) => {
                let mode = old.after_chmod(user, mode & 0o7777, info.is_dir());
                return Ok(Attributes {
                    mode: Some(mode.ok_or(VfsError::NotOwner)?),
                    ..Attributes::default()
                });
            }
            SetAttributes::Owner(owner, group) => {
                if !old.can_chown(user, owner, group) {
                    return Err(VfsError::NotOwner);
                }
                let owner = if owner == u32::MAX { old.owner } else { owner };
                let group = if group == u32::MAX { old.group } else { group };
                let loses_rights = !info.is_dir() && old.without_privileges() != old.mode.0;
                return Ok(Attributes {
                    mode: loses_rights.then(|| old.without_privileges()),
                    owner: Some((owner, group)),
                    ..Attributes::default()
                });
            }
            SetAttributes::Times(times) => times,
        };
        let is_owner = user.is_superuser() || user.euid == old.owner;
        let times = match times {
            SetTimes::Now if is_owner || old.can_access(user, Access::Write) => {
                let now = Some(crate::time::now_nanos());
                NewTimes {
                    atime: now,
                    mtime: now,
                }
            }
            SetTimes::Now => return Err(VfsError::PermissionDenied),
            SetTimes::To(times) if is_owner => times,
            SetTimes::To(_) => return Err(VfsError::NotOwner),
        };
        Ok(Attributes {
            times: Some(times),
            ..Attributes::default()
        })
    }

    fn put_attributes(&mut self, node: NodeRef, new: Attributes) -> FsResult<()> {
        if let Some(mode) = new.mode {
            self.put_mode(node, mode)?;
        }
        if let Some((owner, group)) = new.owner {
            self.put_owner(node, owner, group)?;
        }
        new.times
            .map_or(Ok(()), |times| self.put_times(node, times))
    }

    // Opening and closing

    fn open(&mut self, at: At, options: OpenOptions, user: Credentials) -> FsResult<Arc<OpenCell>> {
        let follow = !(options.no_follow || options.create && options.exclusive);
        let place = self.walk(at, follow, user)?;
        let (node, is_new) = match place.node {
            Some(_) if options.create && options.exclusive => {
                return Err(VfsError::AlreadyExists);
            }
            Some(node) => (node, false),
            None if !options.create => return Err(VfsError::NotFound),
            None if must_be_directory(at.path) => return Err(VfsError::IsDirectory),
            None => {
                let node = self.create_at(&place, NewContent::File, options.mode, user)?;
                (node, true)
            }
        };
        let info = self.info(node)?;
        let name = Name::of(&place);
        let mut is_below = name.as_ref().is_some_and(|name| self.is_below(name, node));
        if options.is_only_path {
            if options.directory && !info.is_dir() {
                return Err(VfsError::NotDirectory);
            }
            self.retain(node)?;
            return Ok(self.add_open(OpenFile {
                read: false,
                write: false,
                flags: options.flags,
                name,
                is_below,
                ..OpenFile::new(Object::Node(node, info.kind), false)
            }));
        }
        self.check_open(node, &info, place.reach, options)?;
        let changes = options.write || options.truncate;
        if !is_new {
            check_open_rights(&info, options, user)?;
        }
        let file = info.metadata;
        if changes && self.is_running(node) {
            return Err(VfsError::TextBusy);
        }
        if info.kind == NodeKind::File && changes {
            self.own(at, name.as_ref(), node, !options.truncate)?;
            self.keep_contents(name.as_ref(), node)?;
            is_below = false;
        }
        if info.kind == NodeKind::File && !is_new {
            // Nobody may change a program and keep the rights of its owner.
            let safe_mode = file.without_privileges();
            if changes && !user.is_superuser() && safe_mode != file.mode.0 {
                self.put_mode(node, safe_mode)?;
            }
            if options.truncate && info.size > 0 {
                self.set_file_size(node, 0)?;
            }
        }
        if info.kind == NodeKind::Fifo {
            return self.open_fifo(node, options);
        }
        let mut stream = None;
        let object = match info.kind {
            NodeKind::Device(DeviceKind::Ptmx) => {
                let index = self.add_pty(user)?;
                stream = Some(Stream::Pty(Arc::clone(self.pty(index)?)));
                Object::PtyMaster(index)
            }
            NodeKind::Device(DeviceKind::PtySlave(pty)) => {
                self.check_pty(pty, user)?;
                stream = Some(self.open_pty_slave(pty)?);
                Object::PtySlave(pty)
            }
            NodeKind::Device(DeviceKind::Input(number)) => {
                return Err(VfsError::IsInput(number));
            }
            NodeKind::Device(DeviceKind::Sound(device)) => {
                return Err(VfsError::IsSound(device));
            }
            NodeKind::Device(DeviceKind::Display) => return Err(VfsError::IsDisplay),
            NodeKind::Device(DeviceKind::Graphics) => return Err(VfsError::IsGraphics),
            NodeKind::Device(DeviceKind::Messages) => return Err(VfsError::IsMessages),
            NodeKind::Device(DeviceKind::Wireless) => return Err(VfsError::IsWireless),
            NodeKind::Device(DeviceKind::Tty) => match options.terminal {
                Some(Terminal::Console(number)) => {
                    Object::Node(node, NodeKind::Device(DeviceKind::Virtual(number)))
                }
                Some(Terminal::Pty(pty)) => {
                    stream = Some(self.open_pty_slave(pty)?);
                    Object::PtySlave(pty)
                }
                None => return Err(VfsError::NoDevice),
            },
            NodeKind::Device(DeviceKind::Front) => Object::Node(
                node,
                NodeKind::Device(DeviceKind::Virtual(console::front())),
            ),
            kind => Object::Node(node, kind),
        };
        if let Object::Node(node, _) = object {
            self.retain(node)?;
            self.tell_all(node, name.as_ref(), notices::OPEN);
            if options.truncate && !is_new {
                self.tell_all(node, name.as_ref(), notices::MODIFY);
            }
        }
        Ok(self.add_open(OpenFile {
            read: options.read,
            write: options.write,
            flags: options.flags,
            name,
            is_below,
            stream,
            ..OpenFile::new(object, options.append)
        }))
    }

    /// Whether this kind of file can be opened in this way, in this place.
    fn check_open(
        &self,
        node: NodeRef,
        info: &NodeInfo,
        reach: Reach,
        options: OpenOptions,
    ) -> FsResult<()> {
        match info.kind {
            NodeKind::Directory if options.write || options.create || options.truncate => {
                return Err(VfsError::IsDirectory);
            }
            NodeKind::Directory => {}
            _ if options.directory => return Err(VfsError::NotDirectory),
            NodeKind::Symlink => return Err(VfsError::TooManySymlinks),
            NodeKind::Socket => return Err(VfsError::NoDevice),
            NodeKind::Fifo | NodeKind::File | NodeKind::Device(_) => {}
        }
        let changes = options.write || options.truncate;
        if changes && info.kind == NodeKind::File && self.is_read_only(node) {
            return Err(VfsError::ReadOnly);
        }
        if changes && !reach.allows(fences::WRITE) {
            return Err(VfsError::ReadOnly);
        }
        // A directory on the way to others shows only these.
        if options.read && !info.is_dir() && !reach.allows(fences::READ) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(())
    }

    /// Whether a file is on a volume that nobody may change.
    fn is_read_only(&self, node: NodeRef) -> bool {
        let mount = self.mount_ref(self.storage(node).mount);
        mount.is_ok_and(|mount| mount.is_read_only)
    }

    /// Opens a named pipe. `File::has_peer` says when the other end is open too.
    fn open_fifo(&mut self, node: NodeRef, options: OpenOptions) -> FsResult<Arc<OpenCell>> {
        let OpenOptions { read, write, .. } = options;
        let known = self.fifos.iter().find(|(other, _)| *other == node);
        let found = match known {
            Some((_, found)) => found.clone(),
            // With nobody there, writing could only fail.
            None if options.is_nonblocking && !read => return Err(VfsError::NoDevice),
            None => {
                self.retain(node)?;
                let new = Numbered::new();
                self.fifos.push((node, new.clone()));
                new
            }
        };
        let mut pipe = found.pipe.lock();
        if options.is_nonblocking && !read && pipe.readers == 0 {
            return Err(VfsError::NoDevice);
        }
        pipe.open(read, write);
        let waits_since = match (read, write) {
            (true, false) => (pipe.writers == 0).then_some(pipe.writer_count),
            (false, true) => (pipe.readers == 0).then_some(pipe.reader_count),
            _ => None,
        };
        drop(pipe);
        found.object().event().map(sched::notify);
        Ok(self.add_open(OpenFile {
            read,
            write,
            flags: options.flags,
            fifo: Some(Fifo { node, waits_since }),
            stream: Some(found.stream()),
            ..OpenFile::new(found.object(), false)
        }))
    }

    fn add_open(&self, file: OpenFile) -> Arc<OpenCell> {
        self.open.add(file)
    }

    fn file<'a>(&'a self, handle: &'a File) -> FsResult<&'a OpenFile> {
        Ok(handle.0.cell()?.get(self))
    }

    fn file_mut<'a>(&'a mut self, handle: &'a File) -> FsResult<&'a mut OpenFile> {
        Ok(handle.0.cell()?.get_mut(self))
    }

    /// The file or directory that is open, if it is one.
    fn open_node(&self, handle: &File) -> FsResult<NodeRef> {
        let file = self.file(handle)?;
        match (file.object, file.fifo) {
            (Object::Node(node, _), _) | (_, Some(Fifo { node, .. })) => Ok(node),
            // Whoever starts a program in a terminal gives the terminal to its user.
            (Object::PtySlave(pty), _) => self.pty_node(pty),
            _ => Err(VfsError::Invalid),
        }
    }

    /// The last one who had it is gone.
    fn close(&mut self, cell: &OpenCell) -> FsResult<()> {
        self.open.remove(cell);
        let owner = LockOwner::OpenFile(cell.number());
        let had_records = !self.records.is_empty() && self.records.release(owner, None);
        let file = cell.get_mut(self);
        let (read, write, object, fifo) = (file.read, file.write, file.object, file.fifo);
        let name = file.name.take();
        if file.lock.is_some() || had_records {
            sched::notify(Event::FileLock);
        }
        let event = object.event();
        match object {
            Object::Node(node, _) => {
                if read || write {
                    let what = match write {
                        true => notices::CLOSE_WRITE,
                        false => notices::CLOSE_NOWRITE,
                    };
                    self.tell_all(node, name.as_ref(), what);
                }
                return self.release(node);
            }
            Object::Pipe(_) => {
                let is_unused = match cell.facts().stream() {
                    Some(Stream::Pipe(pipe)) => pipe.lock().close(read, write),
                    _ => false,
                };
                if is_unused && let Some(Fifo { node, .. }) = fifo {
                    self.fifos.retain(|(other, _)| *other != node);
                    self.release(node)?;
                }
            }
            Object::PtyMaster(index) => {
                let mut pty = self.pty(index)?.lock();
                pty.masters -= 1;
                if pty.masters == 0
                    && let Some(session) = pty.terminal.session
                {
                    let foreground = pty.terminal.end_session();
                    process::hang_up(session, foreground);
                }
                drop(pty);
                self.remove_pty_if_unused(index)?;
            }
            Object::PtySlave(index) => {
                self.pty(index)?.lock().slaves -= 1;
                self.remove_pty_if_unused(index)?;
            }
        }
        event.map(sched::notify);
        Ok(())
    }

    fn create_pipe(&self, flags: u32) -> [Arc<OpenCell>; 2] {
        let new = Numbered::new();
        new.pipe.lock().open(true, true);
        [true, false].map(|read| {
            self.add_open(OpenFile {
                read,
                write: !read,
                // The lowest bit is `O_WRONLY`.
                flags: flags | u32::from(!read),
                stream: Some(new.stream()),
                ..OpenFile::new(new.object(), false)
            })
        })
    }

    fn add_pty(&mut self, user: Credentials) -> FsResult<usize> {
        let index = put(&mut self.ptys, streams::new_pty(Pty::new(user.sandbox)));
        let owner = FileMetadata::new(user.euid, user.egid, 0o620);
        let device = DeviceKind::PtySlave(index);
        let added = self
            .devices("/dev/pts")
            .and_then(|(devices, dir)| devices.add_device(dir, &index.to_string(), owner, device));
        if let Err(err) = added {
            self.ptys[index] = None;
            return Err(err);
        }
        Ok(index)
    }

    /// Programs in a sandbox only get the terminals that were made inside it.
    fn check_pty(&self, index: usize, user: Credentials) -> FsResult<()> {
        let maker = self.pty(index)?.lock().sandbox;
        match user.sandbox {
            Some(own) if !maker.is_some_and(|maker| maker.is_within(own)) => {
                Err(VfsError::PermissionDenied)
            }
            _ => Ok(()),
        }
    }

    fn open_pty_slave(&self, index: usize) -> FsResult<Stream> {
        let found = self.pty(index)?;
        let mut pty = found.lock();
        if pty.masters == 0 || pty.locked {
            return Err(VfsError::Io);
        }
        pty.add_slave();
        Ok(Stream::Pty(Arc::clone(found)))
    }

    /// Its number can be used again when all programs have closed it.
    fn remove_pty_if_unused(&mut self, index: usize) -> FsResult<()> {
        let pty = self.pty(index)?.lock();
        let is_unused = pty.masters == 0 && pty.slaves == 0;
        drop(pty);
        if is_unused {
            self.ptys[index] = None;
            let (devices, dir) = self.devices("/dev/pts")?;
            devices.unlink(dir, &index.to_string())?;
        }
        Ok(())
    }

    /// The file of a pseudo terminal, which is there as long as somebody has the other end.
    fn pty_node(&self, index: usize) -> FsResult<NodeRef> {
        let path = format!("/dev/pts/{index}");
        self.find(path.as_str().into(), true, Credentials::root())
    }

    fn pty(&self, index: usize) -> FsResult<&Arc<Mutex<Pty>>> {
        self.ptys
            .get(index)
            .and_then(Option::as_ref)
            .ok_or(VfsError::Io)
    }

    /// A directory in memory, such as `/dev`.
    fn devices(&mut self, path: &str) -> FsResult<(&mut MemFs, Ino)> {
        let node = self.find(path.into(), true, Credentials::root())?;
        match self.volume_mut(node)? {
            Volume::Memory(fs) => Ok((fs.get_mut(), node.ino)),
            _ => Err(VfsError::Invalid),
        }
    }

    // Reading and writing

    /// Reads at a position, or at that of the open file and moves it.
    fn read(&mut self, handle: &File, at: Option<u64>, output: &mut [u8]) -> FsResult<usize> {
        let file = self.file(handle)?;
        if !file.read {
            return Err(VfsError::BadFd);
        }
        let Object::Node(node, kind) = file.object else {
            // `File::read_stream` is for these.
            return Err(VfsError::Invalid);
        };
        let offset = at.unwrap_or(file.offset.load(Ordering::Relaxed));
        let count = self.read_node(node, kind, offset, output)?;
        if at.is_none() {
            *self.file_mut(handle)?.offset.get_mut() = offset + count as u64;
        }
        if count > 0 {
            self.tell_open(handle, notices::ACCESS);
        }
        Ok(count)
    }

    fn read_node(
        &self,
        node: NodeRef,
        kind: NodeKind,
        offset: u64,
        output: &mut [u8],
    ) -> FsResult<usize> {
        let NodeKind::Device(device) = kind else {
            let volume = self.volume(node)?;
            if matches!(volume, Volume::Proc)
                && let Some(list) = procfs::mount_list(node.ino)
            {
                return read_text(self.mounts_text(list).as_bytes(), offset, output);
            }
            if kind == NodeKind::File && !matches!(volume, Volume::Proc) {
                return self.read_file(node, offset, output);
            }
            return volume.read(node.ino, offset, output);
        };
        match device {
            DeviceKind::Zero | DeviceKind::Full => {
                output.fill(0);
                Ok(output.len())
            }
            DeviceKind::Random | DeviceKind::URandom => {
                crate::entropy::fill_random(output);
                Ok(output.len())
            }
            DeviceKind::Block(device) => {
                let count = clip(device, offset, output.len());
                device
                    .disk()?
                    .read_bytes(device.start_sector * 512 + offset, &mut output[..count])
                    .map_err(|_| VfsError::Io)
            }
            DeviceKind::Keyboard => {
                let mut count = 0;
                while count < output.len()
                    && let Some(scancode) = drivers::keyboard::pop_scancode()
                {
                    output[count] = scancode;
                    count += 1;
                }
                if count == 0 && !output.is_empty() {
                    return Err(VfsError::WouldBlock);
                }
                Ok(count)
            }
            // `read_terminal` is for these.
            DeviceKind::Console
            | DeviceKind::Virtual(_)
            | DeviceKind::Front
            | DeviceKind::Tty
            | DeviceKind::Input(_)
            | DeviceKind::Sound(_) => Err(VfsError::Invalid),
            DeviceKind::Null
            | DeviceKind::Serial
            | DeviceKind::Display
            | DeviceKind::Graphics
            | DeviceKind::Messages
            | DeviceKind::Wireless
            | DeviceKind::Ptmx
            | DeviceKind::PtySlave(_) => Ok(0),
        }
    }

    /// Makes sure that a file survives a power cut. If the volume has a journal, the caller has
    /// to wait for the changes after this.
    fn sync_file(&mut self, node: NodeRef) -> FsResult<()> {
        let node = self.storage(node);
        self.write_back(node, 0..u64::MAX)?;
        self.volume_mut(node)?.sync(false)
    }

    /// Writes at a position, or at that of the open file and moves it.
    fn write(&mut self, handle: &File, at: Option<u64>, input: &[u8]) -> FsResult<usize> {
        let file = self.file(handle)?;
        if !file.write {
            return Err(VfsError::BadFd);
        }
        let Object::Node(node, kind) = file.object else {
            // `File::write_stream` is for these.
            return Err(VfsError::Invalid);
        };
        if file.is_hung_up() {
            return Err(VfsError::Io);
        }
        if let Some(Terminal::Console(number)) = file.object.terminal() {
            let (stops, foreground, is_held) = tty::with_console(number, |console| {
                (
                    console.stops_output(),
                    console.foreground,
                    console.is_held(),
                )
            });
            if stops {
                let terminal = Terminal::Console(number);
                process::check_foreground(terminal, foreground, TerminalUse::Change)?;
            }
            if is_held && !input.is_empty() {
                return Err(VfsError::WouldBlock);
            }
        }
        let offset = match at {
            Some(at) => at,
            None if kind == NodeKind::File && file.append => self.info(node)?.size,
            None => file.offset.load(Ordering::Relaxed),
        };
        let count = match kind {
            NodeKind::Device(device) => self.write_device(device, offset, input)?,
            // `File::write` goes on with these without the lock.
            NodeKind::File if matches!(self.volume(node)?, Volume::Proc) => {
                return Err(VfsError::IsText(node.ino));
            }
            _ => self.write_file(node, offset, input)?,
        };
        if at.is_none() {
            *self.file_mut(handle)?.offset.get_mut() = offset + count as u64;
        }
        if count > 0 {
            self.tell_open(handle, notices::MODIFY);
        }
        Ok(count)
    }

    fn write_device(&self, device: DeviceKind, offset: u64, input: &[u8]) -> FsResult<usize> {
        match device {
            DeviceKind::Console => {
                tty::write(console::FIRST, input);
                Ok(input.len())
            }
            DeviceKind::Virtual(number) => {
                tty::write(number, input);
                Ok(input.len())
            }
            DeviceKind::Serial => {
                for_text(input, |text| {
                    crate::log::serial_print(format_args!("{}", text));
                });
                Ok(input.len())
            }
            DeviceKind::Block(device) => {
                let count = clip(device, offset, input.len());
                if count == 0 && !input.is_empty() {
                    return Err(VfsError::NoSpace);
                }
                device
                    .disk()?
                    .write_bytes(device.start_sector * 512 + offset, &input[..count])
                    .map_err(|error| match error {
                        BlockError::IoError => VfsError::Io,
                        BlockError::ReadOnly => VfsError::NotOwner,
                    })
            }
            DeviceKind::Null | DeviceKind::Zero | DeviceKind::Random | DeviceKind::URandom => {
                Ok(input.len())
            }
            DeviceKind::Full => Err(VfsError::NoSpace),
            // Opening these gives something else.
            DeviceKind::Front
            | DeviceKind::Tty
            | DeviceKind::Keyboard
            | DeviceKind::Input(_)
            | DeviceKind::Sound(_)
            | DeviceKind::Display
            | DeviceKind::Graphics
            | DeviceKind::Messages
            | DeviceKind::Wireless
            | DeviceKind::Ptmx
            | DeviceKind::PtySlave(_) => Err(VfsError::Invalid),
        }
    }

    fn seek(&self, handle: &File, offset: i64, whence: u32) -> FsResult<u64> {
        let file = self.file(handle)?;
        let Object::Node(node, _) = file.object else {
            return Err(VfsError::NotSeekable);
        };
        if file.object.terminal().is_some() {
            return Err(VfsError::NotSeekable);
        }
        let base = match whence {
            0 => 0,
            1 => file.offset.load(Ordering::Relaxed),
            2 => self.info(node)?.size,
            _ => return Err(VfsError::Invalid),
        };
        let target = base
            .checked_add_signed(offset)
            .filter(|target| *target <= i64::MAX as u64)
            .ok_or(VfsError::Invalid)?;
        file.offset.store(target, Ordering::Relaxed);
        if target == 0 {
            let _old = file.entries.lock().take();
        }
        Ok(target)
    }

    /// Goes on with the search for data or a hole from `place`. Without an end, `Err` has the
    /// place to go on from.
    fn seek_extent(
        &self,
        handle: &File,
        mut place: u64,
        wants_data: bool,
    ) -> FsResult<Result<u64, u64>> {
        /// So many are looked at with the lock held.
        const STEPS: usize = 32;

        let Object::Node(node, _) = self.file(handle)?.object else {
            return Err(VfsError::NotSeekable);
        };
        let info = self.info(node)?;
        if info.kind != NodeKind::File {
            return Err(VfsError::Invalid);
        }
        for _ in 0..STEPS {
            if place >= info.size {
                // Every file has a hole behind its end.
                return match wants_data {
                    true => Err(VfsError::NoMoreData),
                    false => self.seek(handle, info.size as i64, 0).map(Ok),
                };
            }
            let (is_data, end) = self.file_extent(node, place, info.size)?;
            if is_data == wants_data {
                return self.seek(handle, place as i64, 0).map(Ok);
            }
            place = end;
        }
        Ok(Err(place))
    }

    fn truncate(&mut self, handle: &File, size: u64) -> FsResult<()> {
        let file = self.file(handle)?;
        match file.object {
            Object::Node(node, NodeKind::File) if file.write => self.set_file_size(node, size)?,
            _ => return Err(VfsError::Invalid),
        }
        self.tell_open(handle, notices::MODIFY);
        Ok(())
    }

    /// Reserves space for a part of a file, or gives it back with `is_hole`. Does as much
    /// as is good at a time, and returns where it stopped.
    fn reserve(&mut self, handle: &File, start: u64, end: u64, is_hole: bool) -> FsResult<u64> {
        let file = self.file(handle)?;
        if !file.write {
            return Err(VfsError::BadFd);
        }
        let done = match file.object {
            Object::Node(node, NodeKind::File) if is_hole => self.punch_file(node, start, end)?,
            Object::Node(node, NodeKind::File) => self.allocate_file(node, start, end)?,
            Object::Node(_, NodeKind::Directory) => return Err(VfsError::IsDirectory),
            Object::Node(..) => return Err(VfsError::NoDevice),
            _ => return Err(VfsError::NotSeekable),
        };
        self.tell_open(handle, notices::MODIFY);
        Ok(done)
    }

    /// Calls `visit` with each entry of an open directory, until it returns
    /// false because the reader has no room for more.
    /// The caller moves the position of the open file, or has the file system alone.
    fn read_directory(
        &self,
        handle: &File,
        visit: &mut dyn FnMut(&DirectoryEntry, u64) -> bool,
    ) -> FsResult<()> {
        let file = self.file(handle)?;
        let Object::Node(node, NodeKind::Directory) = file.object else {
            return Err(VfsError::NotDirectory);
        };
        let known = file.entries.lock().clone();
        let entries = known.map_or_else(
            || {
                let user = process::current_credentials_only();
                let fences = self.fences(user)?;
                let reach = self.reach(&fences, node)?;
                let mut entries = Vec::new();
                let above = self.parent_for(&fences, node)?;
                for (name, ino) in [(".", node.ino), ("..", above.ino)] {
                    entries.push(DirectoryEntry {
                        name: String::from(name),
                        ino,
                        kind: NodeKind::Directory,
                    });
                }
                let mut found = self.list(node)?;
                if user.sandbox.is_some() {
                    found.retain(|entry| {
                        let child = self.child(&fences, node, &entry.name).ok().flatten();
                        let reach = self.reach_in(&fences, (node, reach), &entry.name, child);
                        reach.is_ok_and(Reach::is_visible)
                    });
                }
                entries.extend(found);
                entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
                let entries = Arc::new(entries);
                *file.entries.lock() = Some(Arc::clone(&entries));
                Ok::<_, VfsError>(entries)
            },
            Ok,
        )?;
        let mut position = file.offset.load(Ordering::Relaxed);
        while let Some(entry) = entries.get(usize::try_from(position).unwrap_or(usize::MAX)) {
            if !visit(entry, position + 1) {
                break;
            }
            position += 1;
        }
        file.offset.store(position, Ordering::Relaxed);
        Ok(())
    }

    /// The number of the file system for `stat`.
    fn device(&self, node: NodeRef) -> u64 {
        node.mount as u64 + 1
    }

    fn stat(&self, node: NodeRef) -> FsResult<Stat> {
        Ok(Stat {
            device: self.device(node),
            info: self.info(node)?,
        })
    }

    fn stat_open(&self, handle: &File) -> FsResult<Stat> {
        let file = self.file(handle)?;
        if let Some(fifo) = file.fifo {
            return self.stat(fifo.node);
        }
        let (ino, kind) = match file.object {
            Object::Node(node, _) => return self.stat(node),
            Object::Pipe(pipe) => (pipe, NodeKind::Fifo),
            Object::PtyMaster(pty) => (pty, NodeKind::Device(DeviceKind::Ptmx)),
            Object::PtySlave(pty) => match self.pty_node(pty) {
                Ok(node) => return self.stat(node),
                Err(_) => (pty, NodeKind::Device(DeviceKind::PtySlave(pty))),
            },
        };
        Ok(stat_stream(ino + 1, kind))
    }

    fn poll(&self, handle: &File) -> FsResult<PollReady> {
        let file = self.file(handle)?;
        if file.is_hung_up() {
            return Ok(PollReady {
                read: file.read,
                write: file.write,
                error: true,
                hangup: true,
            });
        }
        let can_read = match (file.object, file.object.terminal()) {
            (Object::Node(_, NodeKind::Device(DeviceKind::Keyboard)), _) => false,
            (_, Some(Terminal::Console(number))) => {
                tty::with_console(number, |console| console.has_input())
            }
            _ => true,
        };
        Ok(PollReady {
            read: can_read && file.read,
            write: file.write,
            ..PollReady::default()
        })
    }

    /// Locks a file for everyone who shares this open file, or unlocks it.
    fn lock(&mut self, handle: &File, wanted: Option<LockKind>) -> FsResult<()> {
        let node = self.open_node(handle)?;
        let own = handle.0.cell()?;
        if let Some(wanted) = wanted {
            let is_taken = self.open.any(|other| {
                let file = other.get(self);
                let locked = match (file.object, file.fifo) {
                    (Object::Node(node, _), _) | (_, Some(Fifo { node, .. })) => node,
                    _ => return false,
                };
                let excludes = |lock| wanted == LockKind::Exclusive || lock == LockKind::Exclusive;
                !Arc::ptr_eq(other, own) && locked == node && file.lock.is_some_and(excludes)
            });
            if is_taken {
                return Err(VfsError::WouldBlock);
            }
        }
        let file = self.file_mut(handle)?;
        let had_lock = file.lock.is_some();
        file.lock = wanted;
        if had_lock {
            sched::notify(Event::FileLock);
        }
        Ok(())
    }

    /// The file that has locks for its parts, and what a lock of this kind needs.
    fn record_node(&self, handle: &File, kind: Option<LockKind>) -> FsResult<NodeRef> {
        let file = self.file(handle)?;
        let is_allowed = match kind {
            Some(LockKind::Shared) => file.read,
            Some(LockKind::Exclusive) => file.write,
            None => true,
        };
        match file.object {
            Object::Node(node, NodeKind::File) if is_allowed => Ok(node),
            Object::Node(_, NodeKind::File) => Err(VfsError::BadFd),
            _ => Err(VfsError::Invalid),
        }
    }

    // Files that the kernel adds

    /// Creates a directory and those that lead to it, unless they exist.
    fn ensure_directory(&mut self, path: &str) -> FsResult<()> {
        let mut end = 0;
        while end < path.len() {
            end = path[end + 1..]
                .find('/')
                .map_or(path.len(), |next| end + 1 + next);
            match self.create(
                path[..end].into(),
                NewContent::Directory,
                0o755,
                Credentials::root(),
            ) {
                Ok(()) | Err(VfsError::AlreadyExists) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Adds a file whose contents stay where the boot loader put them.
    fn add_boot_file(&mut self, path: &str, bytes: &'static [u8]) -> FsResult<()> {
        let (dir, name) = path.rsplit_once('/').ok_or(VfsError::Invalid)?;
        self.ensure_directory(dir)?;
        let dir = if dir.is_empty() { "/" } else { dir };
        let (fs, dir) = self.devices(dir)?;
        fs.add_boot_file(dir, name, boot_file_mode(path), bytes)?;
        Ok(())
    }

    /// Puts the disks and their partitions into `/dev`.
    fn refresh_block_devices(&mut self) -> FsResult<()> {
        let found = block::devices();
        let (devices, dir) = self.devices("/dev")?;
        for entry in devices.list(dir)? {
            if matches!(entry.kind, NodeKind::Device(DeviceKind::Block(_))) {
                devices.unlink(dir, &entry.name)?;
            }
        }
        for (name, device) in found {
            let kind = DeviceKind::Block(device);
            devices.add_device(dir, &name, device_metadata(kind), kind)?;
        }
        Ok(())
    }

    fn refresh_input_devices(&mut self) -> FsResult<()> {
        let sources = drivers::input::all();
        let place = self.find("/dev/input".into(), true, Credentials::root())?;
        let (devices, dir) = self.devices("/dev/input")?;
        let mut known = Vec::new();
        let mut changes = Vec::new();
        for entry in devices.list(dir)? {
            let NodeKind::Device(DeviceKind::Input(number)) = entry.kind else {
                continue;
            };
            if sources.iter().any(|source| source.number == number) {
                known.push(number);
            } else {
                devices.unlink(dir, &entry.name)?;
                changes.push((notices::DELETE, String::from(&*entry.name)));
            }
        }
        for source in sources {
            if !known.contains(&source.number) {
                let kind = DeviceKind::Input(source.number);
                let name = format!("event{}", source.number);
                devices.add_device(dir, &name, device_metadata(kind), kind)?;
                changes.push((notices::CREATE, name));
            }
        }
        for (change, name) in changes {
            self.tell(place, change, 0, &name);
        }
        Ok(())
    }

    fn refresh_sound_devices(&mut self) -> FsResult<()> {
        let mut numbers: Vec<_> = sound::all().iter().map(|card| Some(card.number)).collect();
        if !numbers.is_empty() {
            numbers.push(None);
        }
        let (devices, dir) = self.devices("/dev")?;
        for entry in devices.list(dir)? {
            if matches!(entry.kind, NodeKind::Device(DeviceKind::Sound(_))) {
                devices.unlink(dir, &entry.name)?;
            }
        }
        for card in numbers {
            for is_mixer in [false, true] {
                let device = SoundDevice { card, is_mixer };
                let kind = DeviceKind::Sound(device);
                devices.add_device(dir, &device.name(), device_metadata(kind), kind)?;
            }
        }
        Ok(())
    }

    /// The part of a disk that a file in `/dev` stands for.
    fn block_device(&self, path: &str) -> FsResult<BlockDevice> {
        let node = self.find(path.into(), true, Credentials::root())?;
        match self.info(node)?.kind {
            NodeKind::Device(DeviceKind::Block(device)) => Ok(device),
            _ => Err(VfsError::Invalid),
        }
    }
}

impl OpenFile {
    fn new(object: Object, append: bool) -> Self {
        Self {
            object,
            read: true,
            write: true,
            append,
            flags: 0,
            offset: AtomicU64::new(0),
            is_moving: AtomicBool::new(false),
            progress: ahead::Progress::default(),
            lock: None,
            entries: SpinLock::new(None),
            fifo: None,
            stream: None,
            name: None,
            is_below: false,
            hangups: object.hangups(),
        }
    }
}

/// Whether the user may open a file that exists.
fn check_open_rights(info: &NodeInfo, options: OpenOptions, user: Credentials) -> FsResult<()> {
    let may = |access| info.metadata.can_access(user, access);
    let changes = options.write || options.truncate;
    if options.read && !may(Access::Read) || changes && !may(Access::Write) {
        return Err(VfsError::PermissionDenied);
    }
    Ok(())
}

/// What has no filesystem gets a device number of its own.
fn stat_stream(ino: usize, kind: NodeKind) -> Stat {
    const STREAMS: u64 = 0xff;
    let now = crate::time::now_nanos();
    Stat {
        device: STREAMS,
        info: NodeInfo {
            ino: ino as Ino,
            kind,
            metadata: FileMetadata::new(0, 0, 0o600),
            size: 0,
            links: 1,
            sectors: 0,
            atime: now,
            mtime: now,
            ctime: now,
        },
    }
}

/// Puts a value into the first empty place, and returns its number.
fn put<T>(slots: &mut Vec<Option<T>>, value: T) -> usize {
    match slots.iter().position(Option::is_none) {
        Some(index) => {
            slots[index] = Some(value);
            index
        }
        None => {
            slots.push(Some(value));
            slots.len() - 1
        }
    }
}

/// Puts the names of a path on a stack, with the first one on top.
/// The names in a path that are left, and in the symbolic links on the way.
struct Names<'a> {
    path: &'a str,
    /// The targets of links, and how much of each is done. The last one comes first.
    links: Vec<(String, usize)>,
}

impl<'a> Names<'a> {
    fn new(path: &'a str) -> Self {
        Self {
            path,
            links: Vec::new(),
        }
    }

    /// Goes on with the target of a link, and with the rest after that.
    fn follow(&mut self, target: &str) -> FsResult<()> {
        self.links
            .try_reserve(1)
            .map_err(|_| VfsError::OutOfMemory)?;
        self.links.push((String::from(target), 0));
        Ok(())
    }

    /// Without what means the same directory at the start.
    fn trim(path: &str) -> &str {
        let mut path = path.trim_start_matches('/');
        while let Some(rest) = path.strip_prefix('.')
            && (rest.is_empty() || rest.starts_with('/'))
        {
            path = rest.trim_start_matches('/');
        }
        path
    }

    /// Splits the first name off.
    fn split(path: &str) -> Option<(&str, &str)> {
        let path = Self::trim(path);
        let end = path.find('/').unwrap_or(path.len());
        (end > 0).then(|| path.split_at(end))
    }

    fn next(&mut self) -> Option<Cow<'a, str>> {
        while let Some((target, done)) = self.links.last_mut() {
            if let Some((name, rest)) = Self::split(&target[*done..]) {
                let name = String::from(name);
                *done = target.len() - rest.len();
                return Some(Cow::Owned(name));
            }
            self.links.pop();
        }
        let (name, rest) = Self::split(self.path)?;
        self.path = rest;
        Some(Cow::Borrowed(name))
    }

    fn is_empty(&self) -> bool {
        let mut links = self.links.iter();
        Self::trim(self.path).is_empty()
            && links.all(|(target, done)| Self::trim(&target[*done..]).is_empty())
    }
}

fn ends_with_dot(path: &str) -> bool {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .is_some_and(|name| name == ".")
}

/// Whether a path can only mean a directory, for example `name/`.
fn must_be_directory(path: &str) -> bool {
    path.ends_with('/') || ends_with_dot(path)
}

fn read_text(bytes: &[u8], offset: u64, output: &mut [u8]) -> FsResult<usize> {
    let start = bytes
        .len()
        .min(usize::try_from(offset).unwrap_or(usize::MAX));
    let count = (bytes.len() - start).min(output.len());
    output[..count].copy_from_slice(&bytes[start..start + count]);
    Ok(count)
}

/// Shows bytes as text, whatever they are.
fn for_text(bytes: &[u8], mut show: impl FnMut(&str)) {
    for chunk in bytes.utf8_chunks() {
        show(chunk.valid());
        if !chunk.invalid().is_empty() {
            show("\u{fffd}");
        }
    }
}

/// How much of a request lies within a device.
fn clip(device: BlockDevice, offset: u64, len: usize) -> usize {
    let left = device.len().saturating_sub(offset);
    len.min(usize::try_from(left).unwrap_or(usize::MAX))
}

/// Mode of a file from the boot image, which does not store any.
fn boot_file_mode(path: &str) -> u16 {
    if path.contains("/bin/") || path.contains("/sbin/") {
        0o755
    } else {
        0o644
    }
}

/// Who may use a device. Raw disks, keys and the screen would show other users'
/// data.
fn device_metadata(kind: DeviceKind) -> FileMetadata {
    if matches!(kind, DeviceKind::Sound(_)) {
        // Others could listen to the room.
        return FileMetadata::new(security::ROOT_UID, security::AUDIO_GID, 0o660);
    }
    let mode = match kind {
        DeviceKind::Block(_)
        | DeviceKind::Console
        | DeviceKind::Virtual(_)
        | DeviceKind::Front
        | DeviceKind::Keyboard
        | DeviceKind::Input(_)
        | DeviceKind::Display
        // They say where the kernel is in memory, among other things.
        | DeviceKind::Messages
        | DeviceKind::Wireless => 0o600,
        // A log that everyone may add to.
        DeviceKind::Serial => 0o622,
        _ => 0o666,
    };
    FileMetadata::new(security::ROOT_UID, security::ROOT_GID, mode)
}

fn memory_mount(source: &str, mode: u16) -> Mount {
    let root = FileMetadata::new(security::ROOT_UID, security::ROOT_GID, mode);
    let limit = crate::memory::stats().frames.total_frames * FRAME_SIZE / MEMORY_SHARE;
    Mount {
        id: 0,
        volume: Volume::Memory(Box::new(SharedMutex::new(
            Rank::Volume,
            MemFs::new(root, limit),
        ))),
        covers: None,
        path: String::from("/"),
        source: String::from(source),
        kind: match source {
            "devtmpfs" => "devtmpfs",
            "sysfs" => "sysfs",
            _ => "tmpfs",
        },
        device: None,
        is_read_only: false,
        ignores_setuid: false,
        forbids_programs: false,
        options: String::new(),
        is_detached: false,
    }
}

// Interface for the rest of the kernel.

/// For what changes nothing. Others can look at the file system at the same time.
fn look<T>(f: impl FnOnce(&Vfs) -> T) -> T {
    f(VFS
        .share()
        .as_ref()
        .expect("VFS used before initialization"))
}

/// Looks something up by a path. If a file goes meanwhile, it does so again without others.
fn find_out<T>(f: impl Fn(&Vfs) -> FsResult<T>) -> FsResult<T> {
    match look(&f) {
        Err(VfsError::Stale) => with_vfs(|vfs| f(vfs)),
        result => result,
    }
}

/// The same as `look` for what can delete files on volumes that several threads can change.
fn look_to_change<T>(f: impl FnOnce(&Vfs) -> T) -> T {
    let result = look(f);
    contents::bury_dead();
    result
}

fn with_vfs<T>(f: impl FnOnce(&mut Vfs) -> T) -> T {
    let mut guard = VFS.lock();
    let vfs = guard.as_mut().expect("VFS used before initialization");
    // Those who only looked can have seen new directories of layers.
    vfs.settle();
    // What it adds to the volumes counts for the sandbox of the program.
    let counted = if vfs.fences.is_empty() {
        None
    } else {
        process::current_sandbox().map(|id| (id, vfs.used()))
    };
    let result = f(vfs);
    vfs.settle();
    vfs.forget_deleted();
    saving::announce(vfs);
    if let Some((id, before)) = counted {
        id.add_files(0, vfs.used() - before);
    }
    let unused = core::mem::take(&mut vfs.unused);
    let dead = core::mem::take(&mut vfs.dead);
    drop(guard);
    drop(unused);
    dead.into_iter().for_each(contents::bury);
    result
}

pub fn init(initrd: &Initrd) {
    let mut vfs = Vfs::new();
    set_up(&mut vfs, initrd).expect("cannot set up the file system");
    *VFS.lock() = Some(vfs);
    crate::println!("VFS mounted initrd, devfs, procfs, and tmpfs.");
    self_test();
}

fn set_up(vfs: &mut Vfs, initrd: &Initrd) -> FsResult<()> {
    for path in ["/bin", "/etc", "/dev", "/proc", "/sys", "/tmp"] {
        vfs.ensure_directory(path)?;
    }
    for file in initrd.files() {
        vfs.add_boot_file(file.path, file.data)?;
    }
    vfs.mount("/dev".into(), memory_mount("devtmpfs", 0o755))?;
    vfs.mount("/tmp".into(), memory_mount("tmpfs", 0o1777))?;
    // Where C libraries keep memory and semaphores that programs share by a name.
    vfs.ensure_directory("/dev/shm")?;
    vfs.mount("/dev/shm".into(), memory_mount("tmpfs", 0o1777))?;
    vfs.mount("/sys".into(), memory_mount("sysfs", 0o555))?;
    if firmware::is_uefi() {
        // Programs notice from the directory how the computer was started. The variables are
        // there once somebody mounts them.
        vfs.ensure_directory("/sys/firmware/efi/efivars")?;
        vfs.add_boot_file("/sys/firmware/efi/fw_platform_size", b"64\n")?;
    }
    let proc = Mount {
        id: 0,
        volume: Volume::Proc,
        source: String::from("proc"),
        kind: "proc",
        ..memory_mount("proc", 0o555)
    };
    vfs.mount("/proc".into(), proc)?;
    vfs.nameless = Some(vfs.add_mount(memory_mount("memfd", 0o700)));
    vfs.ensure_directory("/dev/pts")?;
    vfs.ensure_directory("/dev/input")?;
    vfs.ensure_directory("/dev/dri")?;
    let (devices, dir) = vfs.devices("/dev/dri")?;
    let kind = DeviceKind::Display;
    devices.add_device(dir, "card0", device_metadata(kind), kind)?;
    let (devices, dir) = vfs.devices("/dev")?;
    for (name, kind) in [
        ("null", DeviceKind::Null),
        ("zero", DeviceKind::Zero),
        ("full", DeviceKind::Full),
        ("kmsg", DeviceKind::Messages),
        ("random", DeviceKind::Random),
        ("urandom", DeviceKind::URandom),
        ("console", DeviceKind::Console),
        ("serial", DeviceKind::Serial),
        ("keyboard", DeviceKind::Keyboard),
        ("tty", DeviceKind::Tty),
        ("tty0", DeviceKind::Front),
        ("ptmx", DeviceKind::Ptmx),
    ] {
        devices.add_device(dir, name, device_metadata(kind), kind)?;
    }
    if drivers::wireless::is_there() {
        let kind = DeviceKind::Wireless;
        devices.add_device(dir, "wifi", device_metadata(kind), kind)?;
    }
    for number in 0..console::COUNT {
        let kind = DeviceKind::Virtual(number);
        let name = format!("tty{}", number + 1);
        devices.add_device(dir, &name, device_metadata(kind), kind)?;
    }
    for (name, target) in [
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let at = format!("/dev/{name}");
        let content = NewContent::Symlink(target);
        vfs.create(at.as_str().into(), content, 0o777, Credentials::root())?;
    }
    Ok(())
}

/// The root device: `root=` on the kernel command line, or the whole system disk.
/// `root=PARTUUID=` names a partition whatever the kind of disk it is on.
pub fn root_device() -> Option<String> {
    let Some(root) = crate::boot_config::value("root") else {
        return whole_disk();
    };
    match root.strip_prefix("PARTUUID=") {
        Some(guid) => {
            // A system in memory does not touch the disks of the computer.
            if block::is_live() {
                return whole_disk();
            }
            let (disk, partition) = partitions::find(guid)?;
            Some(format!("/dev/{}", disk.partition_name(partition.number)))
        }
        None => Some(String::from(root)),
    }
}

fn whole_disk() -> Option<String> {
    block::first().map(|disk| format!("/dev/{}", disk.name))
}

/// Opens encrypted disks, and repairs damaged ones, before the system starts from them.
const HELPER: &str = "/bin/unlock";
static HAS_DAMAGED_ROOT: AtomicBool = AtomicBool::new(false);

/// The program from the boot files that has to mount the system, if the kernel has not done it.
pub fn root_helper() -> Option<&'static str> {
    let is_damaged = HAS_DAMAGED_ROOT.load(Ordering::Relaxed);
    crate::boot_config::value("rdinit").or(is_damaged.then_some(HELPER))
}

pub fn mount_root() {
    if let Some(program) = root_helper() {
        crate::println!("{} will mount the system.", program);
        return;
    }
    // It finds the disk by this.
    let has_helper = crate::boot_config::value("root").is_some()
        && with_vfs(|vfs| vfs.find(HELPER.into(), true, Credentials::root()).is_ok());
    // `root=` may name a disk that this machine does not have.
    for device in [root_device(), whole_disk()].into_iter().flatten() {
        let mounted = with_vfs(|vfs| {
            let purpose = Purpose {
                adds_journal: true,
                refuses_damage: has_helper,
            };
            let mount = ext2_mount(vfs, &device, purpose)?;
            vfs.mount_as_root(mount);
            Ok::<_, VfsError>(())
        });
        match mounted {
            Ok(()) => {
                crate::println!(
                    "Ext2 mounted from {} as / with devfs, procfs, and tmpfs overlays.",
                    device
                );
                return;
            }
            Err(VfsError::Damaged) if has_helper => {
                crate::println!("{} will repair {} first.", HELPER, device);
                HAS_DAMAGED_ROOT.store(true, Ordering::Relaxed);
                return;
            }
            Err(err) => crate::println!("Cannot mount {}: {}.", device, err),
        }
    }
    crate::println!("WARNING: no root filesystem found; only boot files are available.");
}

/// The volume with the system gets a journal. Others stay as they are.
fn ext2_mount(vfs: &Vfs, source: &str, purpose: Purpose) -> FsResult<Mount> {
    let device = vfs.block_device(source)?;
    vfs.check_device_unused(device)?;
    let (start, count) = (device.start_sector, device.sector_count);
    let fs = Ext2Fs::mount(device.disk()?, start, count, purpose)?;
    Ok(Mount {
        volume: Volume::Ext2(Box::new(fs)),
        source: String::from(source),
        kind: "ext2",
        device: Some(device),
        ..memory_mount("tmpfs", 0o755)
    })
}

/// Reads the options of FAT, such as `uid=1000,umask=077`.
fn fat_rights(options: &MountOptions) -> FsResult<fat::Rights> {
    let mut rights = fat::Rights {
        owner: security::ROOT_UID,
        group: security::ROOT_GID,
        file_mask: 0o022,
        directory_mask: 0o022,
        ahead: crate::time::hardware_ahead(),
        is_read_only: options.is_read_only,
    };
    for option in options.data.split(',').filter(|option| !option.is_empty()) {
        let (name, value) = option.split_once('=').unwrap_or((option, ""));
        let number = |radix| u32::from_str_radix(value, radix).map_err(|_| VfsError::Invalid);
        let mask = || match number(8)? {
            mask @ 0..=0o777 => Ok(mask as u16),
            _ => Err(VfsError::Invalid),
        };
        match name {
            "uid" => rights.owner = number(10)?,
            "gid" => rights.group = number(10)?,
            "umask" => (rights.file_mask, rights.directory_mask) = (mask()?, mask()?),
            "fmask" => rights.file_mask = mask()?,
            "dmask" => rights.directory_mask = mask()?,
            // The minutes that the local time is ahead of UTC.
            "time_offset" => {
                let minutes = value.parse().map_err(|_| VfsError::Invalid)?;
                match minutes {
                    -1440i64..=1440 => rights.ahead = minutes * 60,
                    _ => return Err(VfsError::Invalid),
                }
            }
            // What these ask for is always so.
            "utf8" | "iocharset" | "codepage" | "shortname" | "flush" | "errors" => {}
            _ => return Err(VfsError::Invalid),
        }
    }
    Ok(rights)
}

fn unused_device(source: &str) -> FsResult<BlockDevice> {
    with_vfs(|vfs| {
        let device = vfs.block_device(source)?;
        vfs.check_device_unused(device)?;
        Ok(device)
    })
}

/// Opens a volume of another system, also without stopping others.
fn foreign_mount(source: &str, kind: &str, options: &MountOptions) -> FsResult<Mount> {
    let format = match kind {
        "ext4" if options.data.is_empty() => foreign::Format::Ext4,
        "ext4" => return Err(VfsError::Invalid),
        _ => foreign::Format::Ntfs,
    };
    let rights = fat_rights(options)?;
    // As with a disk that has a switch against writing.
    if !options.is_read_only {
        return Err(VfsError::ReadOnly);
    }
    let device = unused_device(source)?;
    let (start, count) = (device.start_sector, device.sector_count);
    let fs = ForeignFs::mount(device.disk()?, start, count, format, rights)?;
    Ok(Mount {
        source: String::from(source),
        kind: fs.kind(),
        device: Some(device),
        options: match format {
            foreign::Format::Ext4 => String::new(),
            foreign::Format::Ntfs => rights_text(&rights),
        },
        volume: Volume::Foreign(Box::new(Mutex::new(Rank::Volume, fs))),
        ..memory_mount("tmpfs", 0o755)
    })
}

fn rights_text(rights: &fat::Rights) -> String {
    let fat::Rights {
        owner,
        group,
        file_mask,
        directory_mask,
        ..
    } = rights;
    format!("uid={owner},gid={group},fmask={file_mask:04o},dmask={directory_mask:04o}")
}

/// Opens a volume of FAT without stopping others, because a large one takes a while.
fn fat_mount(source: &str, kind: &str, options: &MountOptions) -> FsResult<Mount> {
    let rights = fat_rights(options)?;
    let device = unused_device(source)?;
    let (start, count) = (device.start_sector, device.sector_count);
    let fs = FatFs::mount(device.disk()?, start, count, rights)?;
    let found = fs.kind();
    if (found == "exfat") != (kind == "exfat") {
        return Err(VfsError::Invalid);
    }
    Ok(Mount {
        volume: Volume::Fat(Box::new(Mutex::new(Rank::Volume, fs))),
        source: String::from(source),
        kind: found,
        device: Some(device),
        options: rights_text(&rights),
        ..memory_mount("tmpfs", 0o755)
    })
}

/// Mounts a filesystem on a directory. The caller has checked that the user may.
pub fn mount(source: &str, target: At, kind: &str, options: &MountOptions) -> FsResult<()> {
    // Without this option, a damaged volume cannot become the system.
    let accepts_damage = options.data == "errors=continue";
    let mut opened = match kind {
        "ext2" | "ext3" if accepts_damage => None,
        "vfat" | "msdos" | "exfat" => Some(fat_mount(source, kind, options)?),
        "ext4" | "ntfs" | "ntfs3" => Some(foreign_mount(source, kind, options)?),
        _ if !options.data.is_empty() => return Err(VfsError::Invalid),
        _ => None,
    };
    let result = with_vfs(|vfs| {
        // `unlock` runs from the boot files, and puts the system in their place.
        if matches!(kind, "ext2" | "ext3")
            && matches!(vfs.volume(vfs.root)?, Volume::Memory(_))
            && vfs.find(target, true, Credentials::root())? == vfs.root
        {
            let purpose = Purpose {
                adds_journal: true,
                refuses_damage: !accepts_damage,
            };
            let mount = ext2_mount(vfs, source, purpose)?;
            vfs.mount_as_root(mount);
            return Ok(());
        }
        let mount = match kind {
            _ if let Some(mount) = opened.take() => {
                // Somebody else can have been faster.
                mount
                    .device
                    .map_or(Ok(()), |device| vfs.check_device_unused(device))?;
                mount
            }
            "ext2" | "ext3" => ext2_mount(vfs, source, Purpose::default())?,
            "tmpfs" => memory_mount("tmpfs", 0o1777),
            "efivarfs" => Mount {
                volume: Volume::Firmware(Box::new(SharedMutex::new(
                    Rank::Volume,
                    EfiVars::mount()?,
                ))),
                source: String::from(source),
                kind: "efivarfs",
                ..memory_mount("tmpfs", 0o755)
            },
            _ => return Err(VfsError::NoDevice),
        };
        let mount = Mount {
            is_read_only: options.is_read_only,
            ignores_setuid: options.ignores_setuid,
            forbids_programs: options.forbids_programs,
            ..mount
        };
        vfs.mount(target, mount)
    });
    match result {
        // It has something that only ext4 knows.
        Err(VfsError::Unsupported) if matches!(kind, "ext2" | "ext3") => {
            mount(source, target, "ext4", options)
        }
        result => result,
    }
}

/// Makes a view of a part of a device that is encrypted. See `storage::encrypted`.
pub fn open_encrypted(
    device: BlockDevice,
    start: u64,
    sectors: u64,
    unit: u64,
    key: &[u8; aes::KEY_BYTES],
    name: &str,
) -> FsResult<String> {
    with_vfs(|vfs| vfs.check_device_unused(device))?;
    encrypted::open(device, start, sectors, unit, key, name).map_err(|err| match err {
        MappingError::NoInstructions => VfsError::Unsupported,
        MappingError::Invalid => VfsError::Invalid,
        MappingError::NameTaken => VfsError::AlreadyExists,
        MappingError::NotFound => VfsError::NoDevice,
        MappingError::OutOfMemory => VfsError::OutOfMemory,
    })
}

/// Forgets such a view, unless somebody uses it.
pub fn close_encrypted(name: &str) -> FsResult<()> {
    let device = encrypted::find(name).ok_or(VfsError::NoDevice)?;
    with_vfs(|vfs| vfs.check_device_unused(device))?;
    device.disk()?.flush().map_err(|_| VfsError::Io)?;
    encrypted::close(name).map_err(|_| VfsError::NoDevice)
}

/// With `detaches`, only the path goes away while files are open.
pub fn unmount(target: At, detaches: bool) -> FsResult<()> {
    // Most of it is done without stopping others.
    let _ = saving::wait_for_changes(None);
    saving::between_savings(|vfs| {
        let found = vfs.find(target, true, Credentials::root());
        let is_saving = |node: NodeRef| vfs.is_saving(Some(node.mount));
        match found.is_ok_and(is_saving) {
            true => None,
            false => Some(vfs.unmount(target, detaches)),
        }
    })
}

/// Returns once everything written so far would survive a power cut.
pub fn sync() -> FsResult<()> {
    with_vfs(|vfs| vfs.sync(false))?;
    saving::wait_for_changes(None)?;
    // Also what was written to the disk itself, past any filesystem.
    flush_disk()
}

fn flush_disk() -> FsResult<()> {
    block::flush_all().map_err(|_| VfsError::Io)
}

/// The last call before the computer stops.
pub fn shut_down() {
    let _ = saving::wait_for_changes(None);
    let result = saving::between_savings(|vfs| match vfs.is_saving(None) {
        true => None,
        false => Some(vfs.sync(true)),
    });
    if let Err(err) = result {
        crate::println!("Cannot save all files: {}.", err);
    }
    block::stop_all();
}

/// Makes the files in `/dev/input` match what is plugged in.
pub fn refresh_input_devices() {
    if let Err(err) = with_vfs(Vfs::refresh_input_devices) {
        crate::println!("Cannot list the input devices: {}.", err);
    }
}

/// Makes the files for sound in `/dev` match the cards.
pub fn refresh_sound_devices() {
    if let Err(err) = with_vfs(Vfs::refresh_sound_devices) {
        crate::println!("Cannot list the sound cards: {}.", err);
    }
}

pub fn refresh_block_devices() {
    if let Err(err) = with_vfs(Vfs::refresh_block_devices) {
        crate::println!("Cannot list the partitions: {}.", err);
    }
}

pub fn open(at: At, options: OpenOptions, user: Credentials) -> FsResult<File> {
    let result = match look_to_change(|vfs| vfs.open_shared(at, options, user)) {
        Some(result) => result,
        None => saving::with_space(|vfs| vfs.open(at, options, user)),
    };
    match result {
        Err(VfsError::IsOpen(place)) => open_again(place, options),
        Err(VfsError::IsInput(number)) => {
            // Those that belong to no console hear everything.
            let console = match process::file_context().terminal {
                Some(Terminal::Console(number)) => Some(number),
                _ => None,
            };
            let reader = drivers::input::open(number, console)?;
            Ok(File::from_special(Special::Input(reader), options.flags))
        }
        Err(VfsError::IsSound(device)) => {
            let (plays, records) = match device.is_mixer {
                true => (false, false),
                false => (options.write, options.read),
            };
            let file = sound::open(device.card, plays, records)?;
            Ok(File::from_special(
                Special::Sound(file, device),
                options.flags,
            ))
        }
        Err(VfsError::IsDisplay) => {
            let display = drivers::display::open(current_console())?;
            Ok(File::from_special(Special::Display(display), options.flags))
        }
        Err(VfsError::IsGraphics) => {
            let client = drivers::gpu::sharing::open()?;
            Ok(File::from_special(Special::Graphics(client), options.flags))
        }
        Err(VfsError::IsMessages) => {
            let reader = crate::messages::open();
            Ok(File::from_special(Special::Messages(reader), options.flags))
        }
        Err(VfsError::IsWireless) => {
            if !user.may_administer() {
                return Err(VfsError::PermissionDenied);
            }
            let control = drivers::wireless::open()?;
            Ok(File::from_special(
                Special::Wireless(control),
                options.flags,
            ))
        }
        result => result.map(File::new),
    }
}

/// The console of the current process, or the one in front if it has none.
fn current_console() -> usize {
    match process::file_context().terminal {
        Some(Terminal::Console(number)) => number,
        _ => console::front(),
    }
}

/// Opens `/dev/stdin` and the like. As on BSD, this gives the same open file once more, and
/// not a new one as on Linux: a position in it is shared.
fn open_again(place: OpenPlace, options: OpenOptions) -> FsResult<File> {
    let OpenPlace::Descriptor(pid, number) = place else {
        return Err(VfsError::Invalid);
    };
    // Nobody can use the files of others.
    if process::current_pid() != Some(pid) {
        return Err(VfsError::PermissionDenied);
    }
    let file = process::file(number)?;
    let rights = file.rights();
    if options.create && options.exclusive {
        return Err(VfsError::AlreadyExists);
    }
    if options.read && !rights.read || options.write && !rights.write {
        return Err(VfsError::PermissionDenied);
    }
    if options.directory && file.stat()?.info.kind != NodeKind::Directory {
        return Err(VfsError::NotDirectory);
    }
    Ok(file)
}

/// Keeps what has a name now, such as a socket, so that no new file gets its number as long as
/// somebody has this.
pub fn hold(at: At, user: Credentials) -> FsResult<File> {
    with_vfs(|vfs| {
        let node = vfs.find(at, false, user)?;
        let info = vfs.info(node)?;
        vfs.retain(node)?;
        Ok(vfs.add_open(OpenFile {
            read: false,
            write: false,
            ..OpenFile::new(Object::Node(node, info.kind), false)
        }))
    })
    .map(File::new)
}

/// Opens a directory to start paths from. Its entries need not be readable.
pub fn enter_directory(at: At, user: Credentials) -> FsResult<File> {
    let find = |vfs: &Vfs| {
        let node = vfs.find(at, true, user)?;
        let info = vfs.info(node)?;
        if !info.is_dir() {
            return Err(VfsError::NotDirectory);
        }
        if !info.metadata.can_access(user, Access::Execute) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(node)
    };
    let open = |vfs: &Vfs, node| {
        vfs.add_open(OpenFile {
            read: false,
            write: false,
            ..OpenFile::new(Object::Node(node, NodeKind::Directory), false)
        })
    };
    let shared = find_out(|vfs| {
        let node = find(vfs)?;
        Ok(vfs.retain_shared(node).then(|| open(vfs, node)))
    });
    let result = shared.transpose().unwrap_or_else(|| {
        with_vfs(|vfs| {
            let node = find(vfs)?;
            vfs.retain(node)?;
            Ok(open(vfs, node))
        })
    });
    match result {
        Err(VfsError::IsOpen(place)) => {
            let options = OpenOptions {
                directory: true,
                ..OpenOptions::default()
            };
            open_again(place, options)
        }
        result => result.map(File::new),
    }
}

/// Creates a file in memory that has no name.
pub fn create_nameless(name: &str, mode: u16, seals: u32, user: Credentials) -> FsResult<File> {
    /// Its name for a moment.
    const NEW: &str = "new";
    with_vfs(|vfs| {
        let dir = vfs.nameless.ok_or(VfsError::NotFound)?;
        let node = NewNode {
            content: NewContent::File,
            owner: user.euid,
            group: user.egid,
            mode,
        };
        let ino = vfs.volume_mut(dir)?.create(dir.ino, NEW, &node)?;
        vfs.volume_mut(dir)?.retain(ino);
        vfs.volume_mut(dir)?.unlink(dir.ino, NEW)?;
        let node = NodeRef { ino, ..dir };
        vfs.seals.insert(node, seals);
        Ok(vfs.add_open(OpenFile {
            flags: 0o2,
            name: Some(Name {
                dir,
                name: format!("memfd:{name}"),
            }),
            ..OpenFile::new(Object::Node(node, NodeKind::File), false)
        }))
    })
    .map(File::new)
}

/// Creates a pipe, and returns its ends for reading and writing.
pub fn create_pipe(flags: u32) -> (File, File) {
    let [output, input] = look(|vfs| vfs.create_pipe(flags));
    (File::new(output), File::new(input))
}

impl File {
    fn new(cell: Arc<OpenCell>) -> Self {
        Self(Arc::new(Handle::Tree(cell)))
    }

    fn facts(&self) -> Option<&Facts> {
        self.0.cell().ok().map(|cell| cell.facts())
    }

    pub fn from_special(special: Special, flags: u32) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let status = SpecialStatus {
            flags: AtomicU32::new(flags),
            number: NEXT.fetch_add(1, Ordering::Relaxed),
        };
        Self(Arc::new(Handle::Special(special, status)))
    }

    pub fn special(&self) -> Option<&Special> {
        match &*self.0 {
            Handle::Tree(_) => None,
            Handle::Special(special, _) => Some(special),
        }
    }

    /// Whether both are the same open file.
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn downgrade(&self) -> WeakFile {
        WeakFile(Arc::downgrade(&self.0))
    }

    /// Adds what to wait for when an operation would block.
    pub fn add_events(&self, events: &mut Vec<Event>) {
        match self.special() {
            Some(special) => special.add_events(events),
            None => events.extend(self.facts().and_then(|facts| facts.object().event())),
        }
    }

    pub fn is_socket(&self) -> bool {
        self.special().is_some_and(Special::is_socket)
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        if let Some(special) = self.special() {
            return special.read(output);
        }
        if let Some(result) = self.read_stream(output) {
            return result;
        }
        let result = match look(|vfs| vfs.read_shared(self, None, output)) {
            Some(result) => result,
            None => with_vfs(|vfs| vfs.read(self, None, output)),
        };
        match result {
            Err(VfsError::IsText(ino)) => self.read_made_text(ino, None, output),
            result => result,
        }
    }

    /// Reads a file in `/proc`. Making its text can need any lock, so none is held.
    fn read_made_text(&self, ino: Ino, at: Option<u64>, output: &mut [u8]) -> FsResult<usize> {
        if let Some(pid) = procfs::memory_owner(ino) {
            return self.use_memory(at, |addr| process::read_memory(pid, addr, output));
        }
        let text = procfs::text(ino)?;
        with_vfs(|vfs| {
            let file = vfs.file_mut(self)?;
            let offset = at.unwrap_or(file.offset.load(Ordering::Relaxed));
            let count = read_text(&text, offset, output)?;
            if at.is_none() {
                *file.offset.get_mut() = offset + count as u64;
            }
            Ok(count)
        })
    }

    /// Reads or writes the memory of a process, at the position or at another address.
    fn use_memory(
        &self,
        at: Option<u64>,
        work: impl FnOnce(usize) -> Option<usize>,
    ) -> FsResult<usize> {
        let position: FsResult<_> = look(|vfs| Ok(vfs.file(self)?.offset.load(Ordering::Relaxed)));
        let addr = at.map_or(position, Ok)?;
        let count = work(addr as usize).ok_or(VfsError::Io)?;
        if at.is_none() {
            with_vfs(|vfs| {
                let file = vfs.file_mut(self)?;
                *file.offset.get_mut() = addr.saturating_add(count as u64);
                FsResult::Ok(())
            })?;
        }
        Ok(count)
    }

    /// Writes to a file in `/proc`.
    fn write_made(&self, ino: Ino, at: Option<u64>, input: &[u8]) -> FsResult<usize> {
        match procfs::memory_owner(ino) {
            Some(pid) => self.use_memory(at, |addr| process::write_memory(pid, addr, input)),
            None => procfs::write(ino, input),
        }
    }

    /// The number that `stat` gives for what is not in the tree.
    pub fn number(&self) -> Option<u64> {
        match &*self.0 {
            Handle::Tree(_) => None,
            Handle::Special(_, status) => Some(status.number),
        }
    }

    pub fn internet_socket(&self) -> Option<Arc<crate::net::socket::Socket>> {
        match self.special()? {
            Special::Internet(socket) => Some(Arc::clone(socket)),
            _ => None,
        }
    }

    pub fn read_at(&self, offset: u64, output: &mut [u8]) -> FsResult<usize> {
        self.check_has_position()?;
        if self.is_stream() {
            return Err(self.why_not_at(self.rights().read));
        }
        let result = match look(|vfs| vfs.read_shared(self, Some(offset), output)) {
            Some(result) => result,
            None => with_vfs(|vfs| vfs.read(self, Some(offset), output)),
        };
        match result {
            Err(VfsError::IsText(ino)) => self.read_made_text(ino, Some(offset), output),
            result => result,
        }
    }

    /// Only what is in the tree has a position.
    fn check_has_position(&self) -> FsResult<()> {
        match self.special() {
            Some(_) => Err(VfsError::NotSeekable),
            None => Ok(()),
        }
    }

    /// Why a stream cannot be used at a position.
    fn why_not_at(&self, is_allowed: bool) -> VfsError {
        match is_allowed {
            true => VfsError::NotSeekable,
            false => VfsError::BadFd,
        }
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        if let Some(special) = self.special() {
            return special.write(input);
        }
        if let Some(result) = self.write_stream(input) {
            return result;
        }
        match self.write_to_volume(None, input) {
            Err(VfsError::IsText(ino)) => self.write_made(ino, None, input),
            result => result,
        }
    }

    pub fn write_at(&self, offset: u64, input: &[u8]) -> FsResult<usize> {
        self.check_has_position()?;
        if self.is_stream() {
            return Err(self.why_not_at(self.rights().write));
        }
        match self.write_to_volume(Some(offset), input) {
            Err(VfsError::IsText(ino)) => self.write_made(ino, Some(offset), input),
            result => result,
        }
    }

    /// Writes, and waits for the disk if the file was opened with `O_SYNC` or `O_DSYNC`, or if
    /// too much waits for it.
    fn write_to_volume(&self, at: Option<u64>, input: &[u8]) -> FsResult<usize> {
        const O_DSYNC: u32 = 0o10000;

        if self.status_flags() & O_DSYNC == 0
            && let Some(result) = look(|vfs| vfs.write_shared(self, at, input))
        {
            saving::wait_for_room(false);
            return result;
        }
        let (count, volume, is_sync) = self.without_gaps(|vfs| {
            let count = vfs.write(self, at, input)?;
            let file = vfs.file(self)?;
            let is_sync = self.status_flags() & O_DSYNC != 0;
            let volume = match file.object {
                Object::Node(node, NodeKind::File) => {
                    if is_sync {
                        vfs.sync_file(node)?;
                    }
                    let mount = vfs.mount_ref(node.mount)?;
                    Some((mount.id, matches!(mount.volume, Volume::Fat(_))))
                }
                _ => None,
            };
            Ok((count, volume, is_sync))
        })?;
        if let Some((volume, is_fat)) = volume {
            match is_sync {
                true => saving::wait_for_changes(Some(volume))?,
                false => saving::wait_for_room(is_fat),
            }
        }
        Ok(count)
    }

    pub fn seek(&self, offset: i64, whence: u32) -> FsResult<u64> {
        const SEEK_DATA: u32 = 3;
        const SEEK_HOLE: u32 = 4;

        if let Some(Special::Messages(reader)) = self.special() {
            return reader.seek(offset, whence);
        }
        self.check_has_position()?;
        if !matches!(whence, SEEK_DATA | SEEK_HOLE) {
            return look(|vfs| vfs.seek(self, offset, whence));
        }
        let mut place = u64::try_from(offset).map_err(|_| VfsError::NoMoreData)?;
        if place >= self.stat()?.info.size {
            return match self.stat()?.info.kind {
                NodeKind::File => Err(VfsError::NoMoreData),
                _ => Err(VfsError::Invalid),
            };
        }
        loop {
            match look(|vfs| vfs.seek_extent(self, place, whence == SEEK_DATA))? {
                Ok(found) => return Ok(found),
                Err(next) => place = next,
            }
        }
    }

    pub fn truncate(&self, size: u64) -> FsResult<()> {
        if let Some(result) = look_to_change(|vfs| vfs.truncate_shared(self, size)) {
            return result;
        }
        self.without_gaps(|vfs| vfs.truncate(self, size))
    }

    /// Repeats something once what is missing before it in the file has been written, on volumes
    /// that cannot leave out a part of a file.
    fn without_gaps<T>(&self, mut f: impl FnMut(&mut Vfs) -> FsResult<T>) -> FsResult<T> {
        loop {
            let end = match saving::with_space(&mut f) {
                Err(VfsError::Gap(end)) => end,
                result => return result,
            };
            // With pauses, in which others can use the files, and the disk can follow.
            let mut position = 0;
            while position < end {
                position = saving::with_space(|vfs| vfs.reserve(self, position, end, false))?;
                saving::wait_for_room(true);
                if process::must_end() {
                    return Err(VfsError::WouldBlock);
                }
            }
        }
    }

    /// Makes sure that the file survives a power cut.
    pub fn sync(&self) -> FsResult<()> {
        if let Some(volume) = look(|vfs| vfs.sync_shared(self)) {
            return saving::wait_for_changes(Some(volume));
        }
        let volume = with_vfs(|vfs| {
            let node = vfs.open_node(self)?;
            if matches!(vfs.info(node)?.kind, NodeKind::Device(DeviceKind::Block(_))) {
                flush_disk()?;
                return Ok::<_, VfsError>(None);
            }
            vfs.sync_file(node)?;
            Ok(Some(vfs.mount_ref(vfs.storage(node).mount)?.id))
        })?;
        match volume {
            Some(_) => saving::wait_for_changes(volume),
            None => Ok(()),
        }
    }

    /// Takes a lock, or gives it back.
    pub fn lock(&self, kind: Option<LockKind>) -> FsResult<()> {
        with_vfs(|vfs| vfs.lock(self, kind))
    }

    /// The owner of locks that belong to everyone who shares this open file.
    pub fn as_lock_owner(&self) -> FsResult<LockOwner> {
        Ok(LockOwner::OpenFile(self.0.cell()?.number()))
    }

    /// The lock that prevents this one, if any.
    pub fn find_record(&self, wanted: &Record) -> FsResult<Option<Record>> {
        look(|vfs| {
            let node = vfs.record_node(self, None)?;
            Ok(vfs.records.conflict(node, wanted))
        })
    }

    /// Locks a part of the file. Returns `WouldBlock` if somebody else has a lock there;
    /// with a `waiter`, a process and its thread, it notes that this one waits for them.
    pub fn add_record(&self, wanted: Record, waiter: Option<(Pid, Pid)>) -> FsResult<()> {
        with_vfs(|vfs| {
            let node = vfs.record_node(self, Some(wanted.kind))?;
            if let Some((process, thread)) = waiter
                && let Some(holder) = vfs.records.conflict(node, &wanted)
            {
                vfs.records.wait(thread, process, holder.owner)?;
                return Err(VfsError::WouldBlock);
            }
            vfs.records.add(node, wanted)?;
            // A lock that only allows reading can have replaced a stricter one.
            sched::notify(Event::FileLock);
            Ok(())
        })
    }

    pub fn remove_record(&self, owner: LockOwner, range: ByteRange) -> FsResult<()> {
        with_vfs(|vfs| {
            let node = vfs.record_node(self, None)?;
            vfs.records.remove(node, owner, range)?;
            sched::notify(Event::FileLock);
            Ok(())
        })
    }

    pub fn read_directory(
        &self,
        mut visit: impl FnMut(&DirectoryEntry, u64) -> bool,
    ) -> FsResult<()> {
        if let Some(result) = look(|vfs| vfs.read_directory_shared(self, &mut visit)) {
            return result;
        }
        with_vfs(|vfs| {
            vfs.read_directory(self, &mut visit)?;
            vfs.tell_open(self, notices::ACCESS);
            Ok(())
        })
    }

    pub fn status_flags(&self) -> u32 {
        if let Handle::Special(_, status) = &*self.0 {
            return status.flags.load(Ordering::Relaxed);
        }
        self.0.cell().map_or(0, |cell| cell.flags())
    }

    pub fn set_status_flags(&self, flags: u32, append: bool) {
        if let Handle::Special(_, status) = &*self.0 {
            status.flags.store(flags, Ordering::Relaxed);
            return;
        }
        if let Ok(cell) = self.0.cell() {
            cell.set_flags(flags);
        }
        // Streams have no end where something could be added.
        if !self.is_stream() {
            with_vfs(|vfs| {
                if let Ok(file) = vfs.file_mut(self) {
                    file.append = append;
                }
            });
        }
    }

    pub fn rights(&self) -> FdRights {
        if self.special().is_some() {
            return FdRights {
                read: true,
                write: true,
            };
        }
        self.facts()
            .map_or(FdRights::default(), |facts| facts.rights)
    }

    pub fn poll(&self) -> FsResult<PollReady> {
        if let Some(special) = self.special() {
            return Ok(special.poll());
        }
        if let Some(ready) = self.poll_stream() {
            return Ok(ready);
        }
        look(|vfs| vfs.poll(self))
    }

    /// Path of an open directory, even if somebody has renamed it.
    /// The path of this directory for a program with this root. It has none if it is
    /// not below the root.
    pub fn directory_path(&self, root: Option<&File>) -> FsResult<String> {
        look(|vfs| {
            let root = root.map_or(Ok(vfs.root), |root| vfs.open_node(root))?;
            let user = process::current_credentials_only();
            vfs.directory_path(vfs.open_node(self)?, root, user)
        })
    }

    pub fn stat(&self) -> FsResult<Stat> {
        if let Handle::Special(special, status) = &*self.0 {
            return Ok(stat_stream(status.number as usize, special.kind()));
        }
        look(|vfs| vfs.stat_open(self))
    }

    pub fn volume_stats(&self) -> FsResult<VolumeStats> {
        look(|vfs| Ok(vfs.volume(vfs.storage(vfs.open_node(self)?))?.stats()))
    }

    /// Which disk or partition this is, if it is one.
    pub fn block_device(&self) -> Option<BlockDevice> {
        match self.facts()?.object() {
            Object::Node(_, NodeKind::Device(DeviceKind::Block(device))) => Some(device),
            _ => None,
        }
    }

    /// What may no longer happen to this file, if it is one without a name.
    pub fn seals(&self) -> FsResult<u32> {
        look(|vfs| {
            let node = vfs.open_node(self)?;
            vfs.seals.get(&node).copied().ok_or(VfsError::Invalid)
        })
    }

    pub fn add_seals(&self, added: u32) -> FsResult<()> {
        with_vfs(|vfs| {
            let node = vfs.open_node(self)?;
            let old = vfs.seals.get(&node).copied().ok_or(VfsError::Invalid)?;
            if old & SEAL_SEALS != 0 || !vfs.file(self)?.write {
                return Err(VfsError::NotOwner);
            }
            // Somebody could still write to a mapping.
            if added & SEAL_WRITES != 0 && vfs.is_mapped(node) {
                return Err(VfsError::Busy);
            }
            vfs.seals.insert(node, old | added);
            Ok(())
        })
    }

    /// The path with which it was opened, or its new one after a move. The file can also
    /// be gone from there.
    pub fn path(&self) -> FsResult<String> {
        look(|vfs| {
            let node = vfs.open_node(self)?;
            let Name { dir, name } = vfs.file(self)?.name.as_ref().ok_or(VfsError::NotFound)?;
            if Some(*dir) == vfs.nameless {
                return Ok(format!("/{name} (deleted)"));
            }
            let user = process::current_credentials_only();
            let mut path = vfs.directory_path(*dir, vfs.root, user)?;
            if !path.ends_with('/') {
                path.push('/');
            }
            path += name;
            if vfs.lookup(*dir, name)? != Some(node) {
                path += " (deleted)";
            }
            Ok(path)
        })
    }

    /// Whether it has a position that moves when it is read.
    pub fn is_seekable(&self) -> bool {
        self.facts().is_some_and(|facts| {
            matches!(
                facts.object(),
                Object::Node(_, NodeKind::File | NodeKind::Device(DeviceKind::Block(_)))
            )
        })
    }

    /// Reserves space for a part of a file, which grows if it ends before that. With
    /// `is_hole`, gives the space back instead, and the part reads as zeros.
    pub fn reserve(&self, start: u64, end: u64, is_hole: bool) -> FsResult<()> {
        self.check_has_position()?;
        let mut position = start;
        while position < end {
            // Others can use the files in between.
            position = saving::with_space(|vfs| vfs.reserve(self, position, end, is_hole))?;
        }
        Ok(())
    }

    /// The terminal that this is an end of.
    pub fn terminal(&self) -> Option<Terminal> {
        self.facts()?.object().terminal()
    }

    /// Whether this is a terminal as programs see it, not the master of one.
    pub fn is_terminal(&self) -> bool {
        self.terminal().is_some() && !self.is_pty_master()
    }

    pub fn is_pty_master(&self) -> bool {
        self.facts()
            .is_some_and(|facts| matches!(facts.object(), Object::PtyMaster(_)))
    }

    /// How many bytes a program can read without waiting. For a file, those until its end.
    pub fn readable_bytes(&self) -> FsResult<usize> {
        if let Some(special) = self.special() {
            return special.readable_bytes();
        }
        if let Some(pipe) = self.pipe() {
            return Ok(pipe.lock().readable_bytes());
        }
        if let Some(pty) = self.pty().filter(|_| self.is_pty_master()) {
            return Ok(pty.lock().output_len());
        }
        let waiting = look(|vfs| match vfs.file(self)?.object {
            Object::Node(_, NodeKind::File) => {
                let size = vfs.stat_open(self)?.info.size;
                let rest = size.saturating_sub(vfs.file(self)?.offset.load(Ordering::Relaxed));
                Ok::<_, VfsError>(Some(usize::try_from(rest).unwrap_or(usize::MAX)))
            }
            _ => Ok(None),
        })?;
        waiting.map_or_else(|| self.with_terminal(|terminal| terminal.available()), Ok)
    }

    /// Forgets the input of a terminal, its output that nobody has read yet, or both, as this
    /// end sees them.
    pub fn flush_terminal(&self, input: bool, output: bool) -> FsResult<()> {
        let is_master = self.is_pty_master();
        let (from_keys, to_screen) = match is_master {
            true => (output, input),
            false => (input, output),
        };
        if from_keys {
            self.with_terminal(Discipline::flush)?;
        }
        if to_screen && let Some(pty) = self.pty() {
            pty.lock().forget_output();
            self.tell_waiting();
        }
        Ok(())
    }

    /// Uses the settings of a terminal, from either end. `f` must be quick.
    pub fn with_terminal<T>(&self, f: impl FnOnce(&mut Discipline) -> T) -> FsResult<T> {
        let result = match (self.pty(), self.terminal()) {
            (Some(pty), _) => f(&mut pty.lock().terminal),
            (None, Some(Terminal::Console(number))) => {
                if look(|vfs| vfs.file(self).map(OpenFile::is_hung_up))? {
                    return Err(VfsError::Io);
                }
                tty::with_console(number, f)
            }
            _ => return Err(VfsError::NotTerminal),
        };
        // Other settings can make input available.
        self.tell_waiting();
        Ok(result)
    }

    /// Makes this the terminal of the session that the current process leads. Returns
    /// false if either of them has another one.
    pub fn adopt_terminal(&self) -> FsResult<bool> {
        let terminal = self.terminal().ok_or(VfsError::NotTerminal)?;
        self.with_terminal(|discipline| process::adopt_terminal(terminal, discipline))
    }

    /// Reads what somebody typed, for a call that began at `start`, in milliseconds.
    pub fn read_terminal(
        &self,
        len: usize,
        start: u64,
        is_nonblocking: bool,
    ) -> FsResult<ReadOutcome> {
        if self.special().is_none() && !self.rights().read {
            return Err(VfsError::BadFd);
        }
        let terminal = self.terminal().ok_or(VfsError::NotTerminal)?;
        let read = |discipline: &mut Discipline| {
            process::check_foreground(terminal, discipline.foreground, TerminalUse::Read)?;
            let outcome = discipline.read(len, start, crate::time::uptime_millis());
            if is_nonblocking && !matches!(outcome, ReadOutcome::Ready(_)) {
                let rest = discipline.read_now(len);
                if !rest.is_empty() {
                    return Ok(ReadOutcome::Ready(rest));
                }
            }
            Ok(outcome)
        };
        let pty = match (self.pty(), terminal) {
            (Some(pty), _) => pty,
            (None, Terminal::Console(number)) => {
                if look(|vfs| vfs.file(self).map(OpenFile::is_hung_up))? {
                    return Ok(ReadOutcome::Ready(Vec::new()));
                }
                return tty::with_console(number, read);
            }
            (None, Terminal::Pty(_)) => return Err(VfsError::NotTerminal),
        };
        let mut pty = pty.lock();
        let outcome = read(&mut pty.terminal)?;
        let is_over = pty.masters == 0;
        drop(pty);
        if matches!(outcome, ReadOutcome::Ready(_)) {
            // There may be room for more now.
            self.tell_waiting();
        } else if is_over {
            return Ok(ReadOutcome::Ready(Vec::new()));
        }
        Ok(outcome)
    }
}

/// Ends the use of a terminal by a session. Returns the group in the foreground.
pub fn disconnect_terminal(terminal: Terminal, session: Pid) -> Option<Pid> {
    match terminal {
        Terminal::Console(number) => tty::disconnect(number, session),
        Terminal::Pty(number) => streams::with_pty(number, |pty| {
            let discipline = &mut pty.terminal;
            (discipline.session == Some(session)).then(|| discipline.end_session())?
        })?,
    }
}

pub fn stat(at: At, follow: bool, user: Credentials) -> FsResult<Stat> {
    stat_with_reach(at, follow, user).map(|(stat, _)| stat)
}

fn stat_with_reach(at: At, follow: bool, user: Credentials) -> FsResult<(Stat, Reach)> {
    // `link/` means the directory that the link leads to.
    let follow = follow || must_be_directory(at.path);
    let result = find_out(|vfs| match at.base {
        // Whoever has it open may also ask about it.
        Some(file) if at.path.is_empty() => {
            let reach = vfs.reach_of_open(&vfs.fences(user)?, file);
            Ok((vfs.stat_open(file)?, reach.unwrap_or(Reach::NOTHING)))
        }
        _ => {
            let place = vfs.walk(at, follow, user)?;
            let node = place.node.ok_or(VfsError::NotFound)?;
            let info = place.info.map_or_else(|| vfs.info(node), Ok)?;
            let device = vfs.device(node);
            Ok((Stat { device, info }, place.reach))
        }
    });
    match result {
        Err(VfsError::IsOpen(place)) => {
            let stat = place.file()?.ok_or(VfsError::NotFound)?.stat()?;
            Ok((stat, Reach::EVERYTHING))
        }
        result => result,
    }
}

pub fn volume_stats(at: At, user: Credentials) -> FsResult<VolumeStats> {
    find_out(|vfs| Ok(vfs.volume(vfs.storage(vfs.find(at, true, user)?))?.stats()))
}

/// Checks access without opening the file.
/// If `follow` is not set, this is about a symbolic link itself.
pub fn check_access(at: At, access: &[Access], follow: bool, user: Credentials) -> FsResult<()> {
    let (Stat { info, .. }, reach) = stat_with_reach(at, follow, user)?;
    let is_file = info.kind == NodeKind::File;
    if access.contains(&Access::Write) && !reach.allows(fences::WRITE) {
        return Err(VfsError::ReadOnly);
    }
    if access.contains(&Access::Read) && !info.is_dir() && !reach.allows(fences::READ)
        || access.contains(&Access::Execute) && is_file && !reach.allows(fences::RUN)
    {
        return Err(VfsError::PermissionDenied);
    }
    let is_allowed = access.iter().all(|access| {
        info.metadata.can_access(user, *access)
            && (*access != Access::Execute
                || matches!(info.kind, NodeKind::Directory | NodeKind::Symlink)
                || is_program(&info))
    });
    if is_allowed {
        Ok(())
    } else {
        Err(VfsError::PermissionDenied)
    }
}

/// Without any execute bit, not even root can run a file.
fn is_program(info: &NodeInfo) -> bool {
    info.kind == NodeKind::File && info.metadata.mode.0 & 0o111 != 0
}

/// Reads a whole file for the kernel itself.
pub fn read_file(path: &str) -> FsResult<Vec<u8>> {
    find_out(|vfs| {
        let node = vfs.find(path.into(), true, Credentials::root())?;
        let info = vfs.info(node)?;
        vfs.read_all(node, &info)
    })
}

pub fn create_directory(at: At, mode: u16, user: Credentials) -> FsResult<()> {
    create_node(at, NewContent::Directory, mode, user)
}

/// Creates the name of a socket.
/// Forgets that a thread waits for a lock.
pub fn end_record_wait(thread: Pid) {
    with_vfs(|vfs| vfs.records.end_wait(thread));
}

/// Releases the locks that a process has in parts of a file, or of all files.
pub fn release_records(process: Pid, file: Option<&File>) {
    // Almost always, and this happens whenever a program closes something.
    if look(|vfs| vfs.records.is_empty()) {
        return;
    }
    with_vfs(|vfs| {
        if vfs.records.is_empty() {
            return;
        }
        let node = match file {
            Some(file) => match vfs.record_node(file, None) {
                Ok(node) => Some(node),
                Err(_) => return,
            },
            None => None,
        };
        if vfs.records.release(LockOwner::Process(process), node) {
            sched::notify(Event::FileLock);
        }
    });
}

/// Creates something without contents.
pub fn create_node(at: At, content: NewContent, mode: u16, user: Credentials) -> FsResult<()> {
    saving::change_names(
        |vfs| vfs.create_shared(at, content, mode, user),
        |vfs| vfs.create(at, content, mode, user),
    )
}

pub fn create_symlink(target: &str, at: At, user: Credentials) -> FsResult<()> {
    create_node(at, NewContent::Symlink(target), 0o777, user)
}

pub fn read_link(at: At, user: Credentials) -> FsResult<Vec<u8>> {
    let result = find_out(|vfs| {
        let node = vfs.find(at, false, user)?;
        let volume = vfs.volume(node)?;
        match volume.open_place(node.ino)? {
            Some(place) => Err(VfsError::IsOpen(place)),
            None => {
                let root = at.root.map_or(Ok(vfs.root), |root| vfs.open_node(root))?;
                vfs.target(node, root, user)
            }
        }
    });
    match result {
        Err(VfsError::IsOpen(place)) => Ok(match place.file()? {
            Some(file) => seen(describe(&file)?).into_bytes(),
            None => b"/".to_vec(),
        }),
        result => result,
    }
}

/// What the current program calls something that has this path in the whole system.
pub fn seen(path: String) -> String {
    let context = process::file_context();
    let Some(root) = context.root else {
        return path;
    };
    look(|vfs| match vfs.open_node(&root) {
        Ok(root) => vfs.seen_from(root, path, context.credentials),
        Err(_) => path,
    })
}

/// What `/proc/self/fd` says about an open file: its path, or a number for what has none.
fn describe(file: &File) -> FsResult<String> {
    if let Ok(path) = file.directory_path(None) {
        return Ok(path);
    }
    if !file.is_pty_master() {
        match file.terminal() {
            Some(Terminal::Console(number)) => return Ok(format!("/dev/tty{}", number + 1)),
            Some(Terminal::Pty(number)) => return Ok(format!("/dev/pts/{number}")),
            None => {}
        }
    }
    let Stat { device, info } = file.stat()?;
    let kind = match info.kind {
        NodeKind::Device(DeviceKind::Input(number)) if file.special().is_some() => {
            return Ok(format!("/dev/input/event{number}"));
        }
        NodeKind::Device(DeviceKind::Display) => return Ok(String::from("/dev/dri/card0")),
        NodeKind::Device(DeviceKind::Graphics) => {
            return Ok(String::from("/dev/dri/renderD128"));
        }
        NodeKind::Device(DeviceKind::Messages) => return Ok(String::from("/dev/kmsg")),
        NodeKind::Device(DeviceKind::Wireless) => return Ok(String::from("/dev/wifi")),
        NodeKind::Device(DeviceKind::Sound(device)) => {
            return Ok(format!("/dev/{}", device.name()));
        }
        NodeKind::Fifo if file.special().is_some() => {
            return Ok(String::from("anon_inode:[event]"));
        }
        NodeKind::Fifo => "pipe",
        NodeKind::Socket => "socket",
        _ => {
            return file
                .path()
                .or_else(|_| Ok(format!("file:[{}:{}]", device, info.ino)));
        }
    };
    Ok(format!("{}:[{}]", kind, info.ino))
}

pub fn link(old: At, new: At, follow: bool, user: Credentials) -> FsResult<()> {
    saving::change_names(
        |vfs| vfs.link_shared(old, new, follow, user),
        |vfs| vfs.link(old, new, follow, user),
    )
}

pub fn unlink(at: At, user: Credentials) -> FsResult<()> {
    saving::change_names(
        |vfs| vfs.remove_shared(at, false, user),
        |vfs| vfs.unlink(at, user),
    )
}

pub fn remove_directory(at: At, user: Credentials) -> FsResult<()> {
    saving::change_names(
        |vfs| vfs.remove_shared(at, true, user),
        |vfs| vfs.remove_directory(at, user),
    )
}

pub fn rename(from: At, to: At, may_replace: bool, user: Credentials) -> FsResult<()> {
    saving::change_names(
        |vfs| vfs.rename_shared(from, to, may_replace, user),
        |vfs| vfs.rename(from, to, may_replace, user),
    )
}

pub fn set_mode(at: At, mode: u16, user: Credentials) -> FsResult<()> {
    set_attributes(at, true, SetAttributes::Mode(mode), user)
}

pub fn set_owner(at: At, follow: bool, owner: u32, group: u32, user: Credentials) -> FsResult<()> {
    set_attributes(at, follow, SetAttributes::Owner(owner, group), user)
}

pub fn set_times(at: At, follow: bool, times: SetTimes, user: Credentials) -> FsResult<()> {
    set_attributes(at, follow, SetAttributes::Times(times), user)
}

fn set_attributes(at: At, follow: bool, wanted: SetAttributes, user: Credentials) -> FsResult<()> {
    if let Some(result) = look(|vfs| vfs.set_attributes_shared(at, follow, wanted, user)) {
        return result;
    }
    saving::with_space(|vfs| {
        let (node, name, reach) = vfs.find_named(at, follow, user)?;
        if !reach.allows(fences::WRITE) {
            return Err(VfsError::ReadOnly);
        }
        vfs.own(at, name.as_ref(), node, true)?;
        vfs.keep_details(name.as_ref(), node)?;
        let new = vfs.plan_attributes(node, wanted, user)?;
        vfs.put_attributes(node, new)?;
        vfs.tell_all(node, name.as_ref(), wanted.notice());
        Ok(())
    })
}

fn self_test() {
    test().expect("VFS self-test failed");
    assert!(records::self_test(), "locks for parts of files are wrong");
    assert!(
        efivars::self_test(),
        "any variable of the firmware could change"
    );
    crate::println!("VFS self-test passed.");
}

fn test() -> FsResult<()> {
    let path = At::from("/tmp/self-test");
    let root = Credentials::root();
    let user = Credentials::user(1000, 1000);
    let read_write = OpenOptions {
        read: true,
        write: true,
        create: true,
        mode: 0o600,
        ..OpenOptions::default()
    };
    let mut bytes = [1; 8];

    let zero = open("/dev/zero".into(), read_write, root)?;
    assert!(zero.read(&mut bytes)? == 8 && bytes == [0; 8]);

    let file = open(path, read_write, root)?;
    assert_eq!(file.write(b"0123456789")?, 10);
    // Clones share the position, and one stays open without the other.
    let other = file.clone();
    file.seek(4, 0)?;
    drop(file);
    assert!(other.read(&mut bytes[..2])? == 2 && &bytes[..2] == b"45");
    assert_eq!(other.write_at(5000, b"end")?, 3);
    assert_eq!(other.seek(0, 1)?, 6);
    assert_eq!(other.seek(0, 2)?, 5003);
    other.truncate(3)?;
    other.truncate(6)?;
    assert!(other.read_at(0, &mut bytes)? == 6 && &bytes[..6] == b"012\0\0\0");
    assert_eq!(stat(path, true, user)?.info.links, 1);
    let denied = open(path, read_write, user).err();
    assert_eq!(denied, Some(VfsError::PermissionDenied));
    unlink(path, root)?;
    assert_eq!(stat(path, true, root).err(), Some(VfsError::NotFound));
    assert_eq!(other.read_at(0, &mut bytes)?, 6);

    let (output, input) = create_pipe(0);
    assert_eq!(input.write(b"abc")?, 3);
    drop(input);
    assert_eq!(output.read(&mut bytes)?, 3);
    assert_eq!(output.read(&mut bytes)?, 0);

    let tmp = enter_directory("/tmp".into(), user)?;
    assert_eq!(tmp.directory_path(None)?, "/tmp");
    assert_eq!(tmp.directory_path(Some(&tmp))?, "/");
    let up = At {
        root: None,
        base: Some(&tmp),
        path: "../dev/./null",
    };
    assert_eq!(
        stat(up, true, user)?.info.kind,
        NodeKind::Device(DeviceKind::Null)
    );
    Ok(())
}

/// The group that a terminal has in the foreground.
pub fn foreground_group(terminal: Terminal) -> Option<Pid> {
    terminal.foreground()
}
