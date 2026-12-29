//! `/dev/dri/card0`: the screen that the firmware or the boot loader has set up, for programs.
//!
//! It has no memory of its own that a program could use: programs draw into ordinary memory, and
//! `console::picture` shows it.

use alloc::{
    collections::VecDeque,
    sync::{Arc, Weak},
    vec::Vec,
};

use crate::{
    console::picture::{self, Framebuffer, TILE_ROW, TILE_ROWS},
    fs::{FsResult, PollReady, VfsError, special::new_id},
    memory::{address_space::SharedMemory, frame_allocator::FRAME_SIZE},
    sched::{self, Event},
    security::sandbox::Place,
    sync::spinlock::SpinLock,
};

pub const EVENT_SIZE: usize = 32;
/// The most events that wait for a program, as on Linux.
const MOST_EVENTS: usize = 128;
/// The most pixels in a row, and the most rows.
pub const LONGEST: usize = 8192;
/// The names of the parts. Those of framebuffers come after them.
pub const CRTC: u32 = 1;
pub const ENCODER: u32 = 2;
pub const CONNECTOR: u32 = 3;
const FIRST_FRAMEBUFFER: u32 = 16;
/// How many buffers and framebuffers a program can have.
const MOST_BUFFERS: usize = 1024;

/// The open file.
pub struct Display {
    pub id: usize,
    /// The console on which its pictures are.
    pub console: usize,
    itself: Weak<Self>,
    state: SpinLock<State>,
}

struct State {
    buffers: Vec<(u32, Buffer)>,
    framebuffers: Vec<(u32, Arc<Framebuffer>)>,
    next_buffer: u32,
    next_framebuffer: u32,
    events: VecDeque<[u8; EVENT_SIZE]>,
    flips: u32,
}

#[derive(Clone)]
struct Buffer {
    memory: Arc<SharedMemory>,
    size: usize,
    sandbox: Place,
}

/// Opens the screen for a console. The first program there may change the picture.
pub fn open(console: usize) -> FsResult<Arc<Display>> {
    if crate::console::surface().is_none() {
        return Err(VfsError::NoDevice);
    }
    let id = new_id();
    let _ = picture::become_master(console, id);
    Ok(Arc::new_cyclic(|itself| Display {
        id,
        console,
        itself: itself.clone(),
        state: SpinLock::new(State {
            buffers: Vec::new(),
            framebuffers: Vec::new(),
            next_buffer: 1,
            next_framebuffer: FIRST_FRAMEBUFFER,
            events: VecDeque::new(),
            flips: 0,
        }),
    }))
}

impl Display {
    /// Makes memory for a picture, and returns its name.
    pub fn add_buffer(&self, size: usize, sandbox: Place) -> FsResult<u32> {
        let memory = SharedMemory::new(size).map_err(|_| VfsError::OutOfMemory)?;
        self.add_memory(memory, size, sandbox)
    }

    /// Takes memory that somebody else has made, such as a program for the GPU. The same memory
    /// always has the same name.
    pub fn add_memory(
        &self,
        memory: Arc<SharedMemory>,
        size: usize,
        sandbox: Place,
    ) -> FsResult<u32> {
        let mut state = self.state.lock();
        let mut known = state.buffers.iter();
        if let Some((name, _)) = known.find(|(_, it)| Arc::ptr_eq(&it.memory, &memory)) {
            return Ok(*name);
        }
        if state.buffers.len() >= MOST_BUFFERS {
            return Err(VfsError::OutOfMemory);
        }
        let name = state.next_buffer;
        state.next_buffer += 1;
        let buffer = Buffer {
            memory,
            size,
            sandbox,
        };
        state.buffers.push((name, buffer));
        Ok(name)
    }

    fn buffer(&self, name: u32) -> Option<Buffer> {
        let state = self.state.lock();
        let found = state.buffers.iter().find(|buffer| buffer.0 == name);
        found.map(|buffer| buffer.1.clone())
    }

    pub fn has_buffer(&self, name: u32) -> bool {
        self.buffer(name).is_some()
    }

    /// Mappings and framebuffers keep the memory.
    pub fn remove_buffer(&self, name: u32) -> bool {
        let removed = {
            let mut state = self.state.lock();
            let index = state.buffers.iter().position(|buffer| buffer.0 == name);
            index.map(|index| state.buffers.swap_remove(index))
        };
        removed.is_some()
    }

    /// The memory for a mapping. The upper half of the offset is the name of the buffer.
    pub fn mapping(&self, offset: usize, len: usize) -> FsResult<(Arc<SharedMemory>, usize)> {
        let buffer = u32::try_from(offset >> 32)
            .ok()
            .and_then(|name| self.buffer(name))
            .ok_or(VfsError::Invalid)?;
        let start = offset & 0xffff_ffff;
        let end = start.checked_add(len).ok_or(VfsError::Invalid)?;
        if end > buffer.size {
            return Err(VfsError::Invalid);
        }
        Ok((buffer.memory, start))
    }

    /// Makes a framebuffer of a part of a buffer, whose pixels can be in tiles.
    pub fn add_framebuffer(
        &self,
        buffer: u32,
        [width, height, pitch, offset]: [u32; 4],
        is_tiled: bool,
    ) -> FsResult<u32> {
        let [width, height, pitch, offset] =
            [width, height, pitch, offset].map(|number| number as usize);
        let sizes = 1..=LONGEST;
        if !sizes.contains(&width)
            || !sizes.contains(&height)
            || !pitch.is_multiple_of(4)
            || !offset.is_multiple_of(4)
            || pitch < width * 4
            || is_tiled && !(pitch.is_multiple_of(TILE_ROW) && offset.is_multiple_of(FRAME_SIZE))
        {
            return Err(VfsError::Invalid);
        }
        let Buffer {
            memory,
            size,
            sandbox,
        } = self.buffer(buffer).ok_or(VfsError::NotFound)?;
        let len = match is_tiled {
            true => pitch * height.next_multiple_of(TILE_ROWS),
            false => pitch * (height - 1) + width * 4,
        };
        if offset + len > size {
            return Err(VfsError::Invalid);
        }
        let framebuffer = Arc::new(Framebuffer {
            memory,
            offset,
            pitch,
            is_tiled,
            width,
            height,
            sandbox,
            reported: SpinLock::new(None),
        });
        let mut state = self.state.lock();
        if state.framebuffers.len() >= MOST_BUFFERS {
            return Err(VfsError::OutOfMemory);
        }
        let name = state.next_framebuffer;
        state.next_framebuffer += 1;
        state.framebuffers.push((name, framebuffer));
        Ok(name)
    }

    pub fn framebuffer(&self, name: u32) -> FsResult<Arc<Framebuffer>> {
        let state = self.state.lock();
        let found = state.framebuffers.iter().find(|known| known.0 == name);
        found
            .map(|known| Arc::clone(&known.1))
            .ok_or(VfsError::NotFound)
    }

    pub fn framebuffers(&self) -> Vec<u32> {
        let state = self.state.lock();
        state.framebuffers.iter().map(|known| known.0).collect()
    }

    /// The framebuffer on the screen and the place in it, if this file shows one.
    pub fn shown(&self) -> Option<(u32, usize, usize)> {
        let (shown, left, top) = picture::current(self.console, self.id)?;
        let state = self.state.lock();
        let mut known = state.framebuffers.iter();
        let found = known.find(|known| Arc::ptr_eq(&known.1, &shown))?;
        Some((found.0, left, top))
    }

    /// If it is on the screen, the text comes back.
    pub fn remove_framebuffer(&self, name: u32) -> FsResult<()> {
        let removed = self.framebuffer(name)?;
        let is_shown = picture::current(self.console, self.id)
            .is_some_and(|(shown, ..)| Arc::ptr_eq(&shown, &removed));
        if is_shown {
            picture::show(self.console, self.id, None)?;
        }
        let mut state = self.state.lock();
        state.framebuffers.retain(|known| known.0 != name);
        // `removed` still keeps the memory, so nothing is freed under the lock.
        drop(state);
        Ok(())
    }

    pub fn flip(&self, framebuffer: u32, user_data: Option<u64>) -> FsResult<()> {
        let framebuffer = self.framebuffer(framebuffer)?;
        if self.state.lock().events.len() >= MOST_EVENTS {
            return Err(VfsError::OutOfMemory);
        }
        let itself = user_data.map(|_| self.itself.clone());
        picture::flip(
            self.console,
            self.id,
            framebuffer,
            itself,
            user_data.unwrap_or(0),
        )
    }

    /// The screen shows the framebuffer of the last `flip`, since a time and as a picture with a
    /// number if the chip counts them.
    pub fn finish_flip(&self, user_data: u64, shown_at: Option<(u64, u32)>) {
        const FLIP_COMPLETE: u32 = 2;
        let mut state = self.state.lock();
        state.flips = state.flips.wrapping_add(1);
        let (nanos, number) = shown_at.unwrap_or((crate::time::uptime_nanos(), state.flips));
        let micros = nanos / 1000;
        let mut event = [0; EVENT_SIZE];
        event[..4].copy_from_slice(&FLIP_COMPLETE.to_le_bytes());
        event[4..8].copy_from_slice(&(EVENT_SIZE as u32).to_le_bytes());
        event[8..16].copy_from_slice(&user_data.to_le_bytes());
        event[16..20].copy_from_slice(&((micros / 1_000_000) as u32).to_le_bytes());
        event[20..24].copy_from_slice(&((micros % 1_000_000) as u32).to_le_bytes());
        event[24..28].copy_from_slice(&number.to_le_bytes());
        event[28..].copy_from_slice(&CRTC.to_le_bytes());
        state.events.push_back(event);
        drop(state);
        sched::notify(Event::Special(self.id));
    }

    /// Reads whole events.
    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        let mut state = self.state.lock();
        if state.events.is_empty() {
            return Err(VfsError::WouldBlock);
        }
        let (places, _) = output.as_chunks_mut::<EVENT_SIZE>();
        let mut count = 0;
        for place in places {
            let Some(event) = state.events.pop_front() else {
                break;
            };
            *place = event;
            count += EVENT_SIZE;
        }
        Ok(count)
    }

    pub fn poll(&self) -> PollReady {
        PollReady {
            read: !self.state.lock().events.is_empty(),
            ..PollReady::default()
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        picture::leave(self.console, self.id);
    }
}
