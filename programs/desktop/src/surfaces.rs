//! What programs draw: buffers in shared memory, and surfaces that show them.
//!
//! The memory of a program is never mapped here, because the program can cut it off at any time,
//! and the desktop would end with it. Its pixels are read like a file, once, when it says that
//! they are ready. After that the program can have its buffer back at once.
//!
//! What a program has drawn with the GPU is not read at all ([`crate::graphics`]). It gets such a buffer
//! back when it shows another one.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use wayland_protocols::wp::idle_inhibit::zv1::server::{
    zwp_idle_inhibit_manager_v1::{self, ZwpIdleInhibitManagerV1},
    zwp_idle_inhibitor_v1::{self, ZwpIdleInhibitorV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::{self, WlCompositor},
        wl_region::{self, WlRegion},
        wl_shm::{self, Format, WlShm},
        wl_shm_pool::{self, WlShmPool},
        wl_subcompositor::{self, WlSubcompositor},
        wl_subsurface::{self, WlSubsurface},
        wl_surface::{self, WlSurface},
    },
};

use crate::{
    desktop::Desktop,
    geometry::{Point, Rect, Region},
    graphics::Drawn,
    paint::Picture,
    pixels::Pixels,
    system,
};

/// The number of a surface.
pub type Key = u32;

/// More than any screen has, and little enough that sizes fit into 32 bits.
pub const LONGEST: i32 = 8192;
/// How deep surfaces can be in each other. Programs use two or three levels.
const DEEPEST: usize = 16;

pub struct Pool {
    file: OwnedFd,
    len: Mutex<i32>,
}

/// A picture in the memory of a program.
#[derive(Default)]
pub struct Buffer {
    contents: Contents,
    width: i32,
    height: i32,
    has_opacity: bool,
}

#[derive(Default)]
enum Contents {
    /// The program has made a mistake, and is stopped.
    #[default]
    None,
    Shared {
        pool: Arc<Pool>,
        offset: i32,
        /// Bytes from one row to the next.
        row: i32,
    },
    Gpu(Arc<Drawn>),
}

/// What a program has asked for, and what happens all at once with `commit`.
#[derive(Default)]
pub struct Changes {
    /// A buffer, or nothing to show.
    buffer: Option<Option<(WlBuffer, Arc<Buffer>)>>,
    /// In pixels of the surface, and in those of the buffer.
    damage: Vec<Rect>,
    buffer_damage: Vec<Rect>,
    scale: Option<i32>,
    opaque: Option<Region>,
    /// Without a region, all of the surface takes clicks.
    input: Option<Option<Region>>,
    callbacks: Vec<WlCallback>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Role {
    #[default]
    None,
    Window,
    Popup,
    /// A part of another surface.
    Part(Key),
    Cursor,
    Panel,
}

pub struct Surface {
    pub resource: WlSurface,
    pub role: Role,
    pub picture: Option<Rc<Picture>>,
    scale: i32,
    opaque: Region,
    input: Option<Region>,
    /// What is new since it was drawn.
    pub damage: Vec<Rect>,
    /// The program wants to know when it was drawn.
    pub callbacks: Vec<WlCallback>,
    pending: Changes,
    /// What waits until the GPU has finished the picture, the oldest first.
    unfinished: VecDeque<Changes>,
    /// The buffer that is shown, if it is on the GPU.
    shown: Option<WlBuffer>,
    /// What waits for the surface around this one.
    cached: Option<Changes>,
    waits_for_parent: bool,
    /// Where it is in the surface around it, now and after the next `commit` of that.
    place: Point,
    next_place: Point,
    /// The parts of it from the bottom to the top. Its own number is where it is itself.
    parts: Vec<Key>,
    next_parts: Option<Vec<Key>>,
}

impl Changes {
    /// The picture on the GPU, if there is one.
    fn drawn(&self) -> Option<&Drawn> {
        let (_, buffer) = self.buffer.as_ref()?.as_ref()?;
        match &buffer.contents {
            Contents::Gpu(drawn) => Some(drawn),
            _ => None,
        }
    }

    fn is_finished(&self) -> bool {
        self.drawn().is_none_or(Drawn::is_finished)
    }

    /// Adds changes that came later.
    fn add(&mut self, later: Self) {
        self.buffer = later.buffer.or(self.buffer.take());
        self.damage.extend(later.damage);
        self.buffer_damage.extend(later.buffer_damage);
        self.scale = later.scale.or(self.scale);
        self.opaque = later.opaque.or(self.opaque.take());
        self.input = later.input.or(self.input.take());
        self.callbacks.extend(later.callbacks);
    }
}

impl Buffer {
    pub fn on_gpu(drawn: Arc<Drawn>, (width, height): (i32, i32), has_opacity: bool) -> Self {
        Self {
            contents: Contents::Gpu(drawn),
            width,
            height,
            has_opacity,
        }
    }

    /// Reads some rows of the picture.
    fn read(&self, picture: &mut Picture, rows: Rect) -> std::io::Result<()> {
        let Contents::Shared { pool, offset, row } = &self.contents else {
            return Ok(());
        };
        let width = self.width as usize;
        let start = |y: i32| *offset as u64 + y as u64 * *row as u64;
        let (first, last) = (rows.y as usize, rows.bottom() as usize);
        let pixels = &mut picture.pixels[first * width..last * width];
        if *row == self.width * 4 {
            return system::read_pixels(pool.file.as_fd(), start(rows.y), pixels);
        }
        for (y, row) in (rows.y..).zip(pixels.chunks_mut(width)) {
            system::read_pixels(pool.file.as_fd(), start(y), row)?;
        }
        Ok(())
    }
}

/// Every pixel is the average of a square of `scale` pixels.
fn shrink(large: &Picture, scale: i32) -> Picture {
    let mut small = Picture::new(large.width / scale, large.height / scale);
    let (count, scale) = ((scale * scale) as u32, scale as usize);
    let (width, row) = (small.width as usize, large.width as usize);
    for (at, pixel) in small.pixels.iter_mut().enumerate() {
        let (x, y) = (at % width * scale, at / width * scale);
        let mut sums = [0u32; 4];
        for y in y..y + scale {
            for color in &large.pixels[y * row + x..][..scale] {
                let bytes = color.to_le_bytes();
                sums.iter_mut()
                    .zip(bytes)
                    .for_each(|(sum, byte)| *sum += u32::from(byte));
            }
        }
        *pixel = u32::from_le_bytes(sums.map(|sum| (sum / count) as u8));
    }
    small
}

impl Surface {
    fn new(resource: WlSurface, key: Key) -> Self {
        Self {
            resource,
            role: Role::None,
            picture: None,
            scale: 1,
            opaque: Region::default(),
            input: None,
            damage: Vec::new(),
            callbacks: Vec::new(),
            pending: Changes::default(),
            unfinished: VecDeque::new(),
            shown: None,
            cached: None,
            waits_for_parent: true,
            place: Point::default(),
            next_place: Point::default(),
            parts: vec![key],
            next_parts: None,
        }
    }

    pub fn area(&self) -> Rect {
        self.picture
            .as_ref()
            .map_or(Rect::default(), |picture| picture.area())
    }

    /// Whether a click at a place in the surface is for it.
    fn takes(&self, at: Point) -> bool {
        self.area().contains(at) && self.input.as_ref().is_none_or(|input| input.contains(at))
    }

    fn apply(&mut self, changes: Changes) {
        self.scale = changes.scale.unwrap_or(self.scale);
        self.callbacks.extend(changes.callbacks);
        if let Some(input) = changes.input {
            self.input = input;
        }
        let mut damage = changes.damage;
        let scale = self.scale;
        damage.extend(changes.buffer_damage.iter().map(|area| {
            let (x, y) = (area.x.div_euclid(scale), area.y.div_euclid(scale));
            let end = |end: i32| end.saturating_add(scale - 1).div_euclid(scale);
            Rect::new(x, y, end(area.right()) - x, end(area.bottom()) - y)
        }));
        match changes.buffer {
            Some(Some((resource, buffer))) => {
                self.show(&buffer, damage);
                if let Contents::Gpu(_) = buffer.contents {
                    self.keep(Some(resource));
                } else {
                    self.keep(None);
                    resource.release();
                }
            }
            Some(None) => {
                self.picture = None;
                self.keep(None);
            }
            None => {}
        }
        if let Some(opaque) = changes.opaque {
            self.opaque = opaque;
        }
        if let Some(picture) = &mut self.picture {
            let area = picture.area();
            let is_covered = self.opaque.rects().iter().any(|part| part.covers(area));
            if is_covered && !picture.is_opaque {
                Rc::make_mut(picture).is_opaque = true;
            }
        }
    }

    /// Remembers which buffer is shown, and gives the last one back if it is another. The GPU does
    /// not read that any more, because the desktop always waits for it.
    fn keep(&mut self, buffer: Option<WlBuffer>) {
        if self.shown != buffer
            && let Some(old) = std::mem::replace(&mut self.shown, buffer)
        {
            old.release();
        }
    }

    fn show(&mut self, buffer: &Buffer, damage: Vec<Rect>) {
        if let Contents::Gpu(drawn) = &buffer.contents {
            // Programs learn that this screen needs no larger pictures.
            let picture = Picture {
                width: buffer.width,
                height: buffer.height,
                pixels: Pixels::foreign(Arc::clone(drawn) as _),
                is_opaque: !buffer.has_opacity,
            };
            let whole = picture.area();
            let mut new = Region::default();
            if self.area() == whole {
                damage.into_iter().for_each(|area| new.add(area));
                new.clip(whole);
            } else {
                new.add(whole);
            }
            self.damage.extend_from_slice(new.rects());
            self.picture = Some(Rc::new(picture));
            return;
        }
        let size = (buffer.width / self.scale, buffer.height / self.scale);
        let whole = Rect::at(Point::default(), size);
        let was_on_gpu = |picture: &Rc<Picture>| picture.pixels.is_foreign();
        let is_new = self.area() != whole || self.picture.as_ref().is_some_and(was_on_gpu);
        let mut picture = match self.picture.take() {
            Some(picture) if !is_new && !picture.pixels.is_foreign() => picture,
            _ => Rc::new(Picture::new(size.0, size.1)),
        };
        let mut new = Region::default();
        if is_new {
            new.add(whole);
        }
        damage.into_iter().for_each(|area| new.add(area));
        new.clip(whole);
        let pixels = Rc::make_mut(&mut picture);
        if self.scale == 1 {
            for area in new.rects() {
                // A program that gives a bad file sees a bad picture.
                let _ = buffer.read(pixels, *area);
            }
        } else if !new.is_empty() {
            let mut large = Picture::new(buffer.width, buffer.height);
            let all = large.area();
            let _ = buffer.read(&mut large, all);
            *pixels = shrink(&large, self.scale);
        }
        pixels.is_opaque = !buffer.has_opacity;
        self.damage.extend_from_slice(new.rects());
        self.picture = Some(picture);
    }
}

impl Desktop {
    /// The surface with all its parts, from the bottom to the top, and where they are.
    pub fn tree(&self, key: Key, place: Point) -> Vec<(Key, Point)> {
        let mut all = Vec::new();
        self.collect(key, place, 0, &mut all);
        all
    }

    fn collect(&self, key: Key, place: Point, depth: usize, all: &mut Vec<(Key, Point)>) {
        let Some(surface) = self.surfaces.get(&key) else {
            return;
        };
        // Parts of something that is not shown are not shown either.
        if surface.picture.is_none() || depth > DEEPEST {
            return;
        }
        for part in &surface.parts {
            if *part == key {
                all.push((key, place));
            } else if let Some(child) = self.surfaces.get(part) {
                self.collect(*part, place + child.place, depth + 1, all);
            }
        }
    }

    /// The uppermost surface of a tree that takes clicks at a place on the screen.
    pub fn part_at(&self, key: Key, place: Point, at: Point) -> Option<(Key, Point)> {
        let tree = self.tree(key, place);
        tree.into_iter()
            .rev()
            .find(|(key, place)| self.surfaces[key].takes(at - *place))
    }

    /// Whether the window that a surface belongs to can be seen.
    pub fn is_seen(&self, mut key: Key) -> bool {
        for _ in 0..=DEEPEST {
            match self.surfaces.get(&key).map(|it| &it.role) {
                Some(Role::Part(parent)) => key = *parent,
                _ => return self.is_visible(key),
            }
        }
        false
    }

    fn waits_for_parent(&self, key: Key) -> bool {
        let mut key = key;
        for _ in 0..=DEEPEST {
            let Some(surface) = self.surfaces.get(&key) else {
                return false;
            };
            match surface.role {
                Role::Part(_) if surface.waits_for_parent => return true,
                Role::Part(parent) => key = parent,
                _ => return false,
            }
        }
        false
    }

    fn commit(&mut self, key: Key) {
        let waits = self.waits_for_parent(key);
        let Some(surface) = self.surfaces.get_mut(&key) else {
            return;
        };
        let changes = std::mem::take(&mut surface.pending);
        if !surface.unfinished.is_empty() || !changes.is_finished() {
            surface.unfinished.push_back(changes);
        } else if waits {
            surface.cached.get_or_insert_default().add(changes);
        } else {
            self.apply(key, changes, 0);
        }
    }

    /// What becomes readable when the GPU has finished pictures. Those that it has finished since they
    /// came are among them, or nobody would notice.
    pub fn unfinished(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        let first = self
            .surfaces
            .values()
            .filter_map(|it| it.unfinished.front());
        first.filter_map(Changes::drawn).map(Drawn::file)
    }

    /// Shows everything that is finished now.
    pub fn go_on(&mut self) {
        let waits = |surface: &&Surface| !surface.unfinished.is_empty();
        let all = self.surfaces.iter().filter(|(_, surface)| waits(surface));
        let keys: Vec<Key> = all.map(|(key, _)| *key).collect();
        for key in keys {
            while let Some(surface) = self.surfaces.get_mut(&key)
                && let Some(changes) = surface.unfinished.pop_front_if(|it| it.is_finished())
            {
                // The surface around it may have gone on already, so this does not wait for that.
                self.apply(key, changes, 0);
            }
        }
    }

    fn apply(&mut self, key: Key, changes: Changes, depth: usize) {
        let Some(surface) = self.surfaces.get_mut(&key) else {
            return;
        };
        // Changes from before it became independent.
        let mut all = surface.cached.take().unwrap_or_default();
        all.add(changes);
        surface.apply(all);
        if let Some(parts) = surface.next_parts.take() {
            surface.parts = parts;
        }
        self.wants_frame = true;
        for part in surface.parts.clone() {
            if part == key || depth > DEEPEST {
                continue;
            }
            if let Some(child) = self.surfaces.get_mut(&part) {
                child.place = child.next_place;
                if let Some(cached) = child.cached.take() {
                    self.apply(part, cached, depth + 1);
                }
            }
        }
        self.shell_has_new_contents(key);
        self.panel_has_new_contents(key);
    }

    /// Gives a surface its purpose, which it keeps. Returns false if it has another one.
    pub fn give_role(&mut self, key: Key, role: Role) -> bool {
        let Some(surface) = self.surfaces.get_mut(&key) else {
            return false;
        };
        let is_free = surface.role == Role::None || surface.role == role;
        if is_free {
            surface.role = role;
        }
        is_free
    }

    fn pending(&mut self, key: Key) -> Option<&mut Changes> {
        self.surfaces
            .get_mut(&key)
            .map(|surface| &mut surface.pending)
    }
}

pub fn key_of(surface: &WlSurface) -> Key {
    surface.data::<Key>().copied().unwrap_or(0)
}

fn region_of(region: &WlRegion) -> Region {
    let parts = region.data::<Mutex<Region>>();
    parts.map_or_else(Region::default, |parts| {
        parts.lock().unwrap_or_else(PoisonError::into_inner).clone()
    })
}

impl GlobalDispatch<WlCompositor, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlCompositor>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        data.init(resource, ());
    }
}

impl Dispatch<WlCompositor, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &WlCompositor,
        request: wl_compositor::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let key = desktop.new_key();
                let surface = data.init(id, key);
                desktop.surfaces.insert(key, Surface::new(surface, key));
            }
            wl_compositor::Request::CreateRegion { id } => {
                data.init(id, Mutex::new(Region::default()));
            }
            _ => {}
        }
    }
}

impl GlobalDispatch<ZwpIdleInhibitManagerV1, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpIdleInhibitManagerV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        data.init(resource, ());
    }
}

impl Dispatch<ZwpIdleInhibitManagerV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &ZwpIdleInhibitManagerV1,
        request: zwp_idle_inhibit_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        if let zwp_idle_inhibit_manager_v1::Request::CreateInhibitor { id, surface } = request {
            let inhibitor = data.init(id, ());
            desktop.awake.push((inhibitor, key_of(&surface)));
        }
    }
}

impl Dispatch<ZwpIdleInhibitorV1, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ZwpIdleInhibitorV1,
        _: zwp_idle_inhibitor_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }

    fn destroyed(desktop: &mut Self, _: ClientId, inhibitor: &ZwpIdleInhibitorV1, (): &()) {
        desktop.awake.retain(|(it, _)| it != inhibitor);
    }
}

impl Dispatch<WlRegion, Mutex<Region>> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlRegion,
        request: wl_region::Request,
        region: &Mutex<Region>,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        let mut region = region.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => {
                region.add(Rect::new(x, y, width, height));
            }
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => {
                region.remove(Rect::new(x, y, width, height));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WlSurface,
        request: wl_surface::Request,
        key: &Key,
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let Some(pending) = desktop.pending(*key) else {
            return;
        };
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                let buffer = buffer.and_then(|resource| {
                    let buffer = resource.data::<Arc<Buffer>>()?.clone();
                    Some((resource, buffer))
                });
                pending.buffer = Some(buffer);
            }
            wl_surface::Request::Damage {
                x,
                y,
                width,
                height,
            } => {
                pending.damage.push(Rect::new(x, y, width, height));
            }
            wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => {
                pending.buffer_damage.push(Rect::new(x, y, width, height));
            }
            wl_surface::Request::Frame { callback } => {
                pending.callbacks.push(data.init(callback, ()));
            }
            wl_surface::Request::SetOpaqueRegion { region } => {
                pending.opaque = Some(region.as_ref().map(region_of).unwrap_or_default());
            }
            wl_surface::Request::SetInputRegion { region } => {
                pending.input = Some(region.as_ref().map(region_of));
            }
            wl_surface::Request::SetBufferScale { scale } if (1..=8).contains(&scale) => {
                pending.scale = Some(scale);
            }
            wl_surface::Request::SetBufferScale { .. } => {
                resource.post_error(wl_surface::Error::InvalidScale, "scale out of range");
            }
            wl_surface::Request::Commit => desktop.commit(*key),
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &WlSurface, key: &Key) {
        desktop.forget_shell(*key);
        desktop.forget_panel(*key);
        desktop.forget_focus(*key);
        let removed = desktop.surfaces.remove(key);
        if let Some(Role::Part(parent)) = removed.map(|surface| surface.role)
            && let Some(parent) = desktop.surfaces.get_mut(&parent)
        {
            parent.parts.retain(|part| part != key);
        }
        desktop.wants_frame = true;
    }
}

impl Dispatch<WlCallback, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlCallback,
        _: wl_callback::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}

impl GlobalDispatch<WlSubcompositor, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlSubcompositor>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        data.init(resource, ());
    }
}

impl Dispatch<WlSubcompositor, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WlSubcompositor,
        request: wl_subcompositor::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let wl_subcompositor::Request::GetSubsurface {
            id,
            surface,
            parent,
        } = request
        else {
            return;
        };
        let (key, parent) = (key_of(&surface), key_of(&parent));
        data.init(id, key);
        // Nothing can be a part of itself.
        let mut above = Some(parent);
        let mut depth = 0;
        while let Some(next) = above {
            if next == key || depth > DEEPEST {
                let error = wl_subcompositor::Error::BadParent;
                resource.post_error(error, "the parent is not possible");
                return;
            }
            depth += 1;
            above = match desktop.surfaces.get(&next).map(|surface| surface.role) {
                Some(Role::Part(parent)) => Some(parent),
                _ => None,
            };
        }
        if !desktop.give_role(key, Role::Part(parent)) {
            let error = wl_subcompositor::Error::BadSurface;
            resource.post_error(error, "the surface has another role");
            return;
        }
        if let Some(parent) = desktop.surfaces.get_mut(&parent) {
            let current = parent.parts.clone();
            parent.next_parts.get_or_insert(current).push(key);
        }
    }
}

impl Dispatch<WlSubsurface, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WlSubsurface,
        request: wl_subsurface::Request,
        key: &Key,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        let Some(surface) = desktop.surfaces.get_mut(key) else {
            return;
        };
        let (sibling, is_above) = match request {
            wl_subsurface::Request::SetPosition { x, y } => {
                surface.next_place = Point::new(x, y);
                return;
            }
            wl_subsurface::Request::SetSync => {
                surface.waits_for_parent = true;
                return;
            }
            wl_subsurface::Request::SetDesync => {
                surface.waits_for_parent = false;
                if !desktop.waits_for_parent(*key) {
                    desktop.apply(*key, Changes::default(), 0);
                }
                return;
            }
            wl_subsurface::Request::PlaceAbove { sibling } => (sibling, true),
            wl_subsurface::Request::PlaceBelow { sibling } => (sibling, false),
            _ => return,
        };
        let Role::Part(parent) = surface.role else {
            return;
        };
        let Some(parent) = desktop.surfaces.get_mut(&parent) else {
            return;
        };
        let mut parts = parent
            .next_parts
            .take()
            .unwrap_or_else(|| parent.parts.clone());
        parts.retain(|part| part != key);
        match parts.iter().position(|part| *part == key_of(&sibling)) {
            Some(at) => {
                parts.insert(at + usize::from(is_above), *key);
                parent.next_parts = Some(parts);
            }
            None => {
                resource.post_error(wl_subsurface::Error::BadSurface, "this is no sibling");
            }
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &WlSubsurface, key: &Key) {
        let Some(surface) = desktop.surfaces.get_mut(key) else {
            return;
        };
        if let Role::Part(parent) = std::mem::take(&mut surface.role)
            && let Some(parent) = desktop.surfaces.get_mut(&parent)
        {
            parent.parts.retain(|part| part != key);
            if let Some(parts) = &mut parent.next_parts {
                parts.retain(|part| part != key);
            }
        }
        desktop.wants_frame = true;
    }
}

impl GlobalDispatch<WlShm, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlShm>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let shm = data.init(resource, ());
        shm.format(Format::Argb8888);
        shm.format(Format::Xrgb8888);
    }
}

impl Dispatch<WlShm, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        resource: &WlShm,
        request: wl_shm::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let wl_shm::Request::CreatePool { id, fd, size } = request else {
            return;
        };
        let file = File::from(fd);
        // Reading from anything else could take for ever.
        let is_memory = file.metadata().is_ok_and(|it| it.is_file());
        let pool = Pool {
            file: file.into(),
            len: Mutex::new(size),
        };
        data.init(id, Arc::new(pool));
        if size <= 0 {
            resource.post_error(wl_shm::Error::InvalidStride, "a pool needs a size");
        } else if !is_memory {
            resource.post_error(wl_shm::Error::InvalidFd, "this is no memory");
        }
    }
}

impl Dispatch<WlShmPool, Arc<Pool>> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        resource: &WlShmPool,
        request: wl_shm_pool::Request,
        pool: &Arc<Pool>,
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let mut len = pool.len.lock().unwrap_or_else(PoisonError::into_inner);
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let has_opacity = format == WEnum::Value(Format::Argb8888);
                let buffer = Buffer {
                    contents: Contents::Shared {
                        pool: Arc::clone(pool),
                        offset,
                        row: stride,
                    },
                    width,
                    height,
                    has_opacity,
                };
                data.init(id, Arc::new(buffer));
                let end = i64::from(offset) + i64::from(stride) * i64::from(height);
                let fits = (1..=LONGEST).contains(&width)
                    && (1..=LONGEST).contains(&height)
                    && offset >= 0
                    && stride >= width * 4
                    && end <= i64::from(*len);
                if !has_opacity && format != WEnum::Value(Format::Xrgb8888) {
                    resource.post_error(wl_shm::Error::InvalidFormat, "unknown format");
                } else if !fits {
                    resource.post_error(wl_shm::Error::InvalidStride, "it is not in the pool");
                }
            }
            // It can only grow.
            wl_shm_pool::Request::Resize { size } => *len = size.max(*len),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, Arc<Buffer>> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlBuffer,
        _: wl_buffer::Request,
        _: &Arc<Buffer>,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}

pub type Surfaces = HashMap<Key, Surface>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_for_sharper_screens_shrink() {
        let large = Picture {
            pixels: [
                0xff00_0000,
                0xff00_0004,
                9,
                9,
                0xff00_0008,
                0xff00_000c,
                9,
                9,
            ]
            .into_iter()
            .collect(),
            ..Picture::new(4, 2)
        };
        let small = shrink(&large, 2);
        assert_eq!((small.width, small.height), (2, 1));
        assert_eq!(small.pixels, [0xff00_0006, 9]);
    }
}
