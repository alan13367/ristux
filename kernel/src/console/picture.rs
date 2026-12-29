//! Pictures that programs show in place of the text of a console.
//!
//! The memory of the screen is never given to a program. The thread that draws the text also shows
//! pictures, and only while their console is in front. So nobody can keep the screen, and no
//! program has to do anything when another console comes to the front.
//!
//! If the chip can read the memory of a program, the thread lets it do that, and waits for the
//! start of the next picture. Otherwise it copies what is new.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{COUNT, FIRST, HAS_CHANGED, front};
use crate::{
    drivers::{display::Display, framebuffer::Surface, screens},
    fs::{FsResult, VfsError},
    memory::address_space::SharedMemory,
    sched::{self, Event},
    security::sandbox::Place as Sandbox,
    sync::spinlock::SpinLock,
};

/// The most areas that are copied one by one.
const MOST_AREAS: usize = 16;
/// How many pixels go to the screen at once.
const CHUNK: usize = 256;
/// The bytes in a row of a tile, and its rows.
pub const TILE_ROW: usize = 512;
pub const TILE_ROWS: usize = 8;

/// Four bytes for each pixel: blue, green, red, and one that means nothing.
pub struct Framebuffer {
    pub memory: Arc<SharedMemory>,
    /// Where the first pixel is, in bytes, and how far the rows are from each other. Both can be
    /// divided by 4.
    pub offset: usize,
    pub pitch: usize,
    /// Whether the pixels are in tiles of 4 KiB with 8 rows of 512 bytes each, which the GPU
    /// draws much faster. The start and the distance of the rows fit to that.
    pub is_tiled: bool,
    pub width: usize,
    pub height: usize,
    /// Whose memory it is
    pub sandbox: Sandbox,
    /// What the program has said to be new since the last flip to it, if it did.
    pub reported: SpinLock<Option<Vec<Area>>>,
}

/// Pixels from the left and the top. The last ones are not part of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Area {
    pub left: usize,
    pub top: usize,
    pub right: usize,
    pub bottom: usize,
}

/// What a program asked for with its last change.
struct Flip {
    display: Weak<Display>,
    user_data: u64,
}

struct Picture {
    framebuffer: Arc<Framebuffer>,
    /// The pixel of it in the upper left corner of the screen.
    left: usize,
    top: usize,
    /// What the screen does not show yet, in pixels of the framebuffer.
    damage: Vec<Area>,
    /// How many changes there were, and how many of them the screen shows.
    wanted: u64,
    shown: u64,
    flip: Option<Flip>,
}

struct Place {
    /// The open file that may change the picture.
    master: Option<usize>,
    picture: Option<Picture>,
}

static PLACES: SpinLock<[Place; COUNT]> = SpinLock::new(
    [const {
        Place {
            master: None,
            picture: None,
        }
    }; COUNT],
);
/// The console whose picture is on the screen, counted from 1, or 0 for text.
static ON_SCREEN: AtomicUsize = AtomicUsize::new(0);
/// Whether the chip reads the memory of a program.
static IS_DIRECT: AtomicBool = AtomicBool::new(false);

/// How the thread has shown a picture.
#[derive(Eq, PartialEq)]
pub(super) enum Way {
    /// There is none.
    Text,
    Copied,
    /// The chip reads it, and has begun with it now.
    Direct,
}

impl Area {
    pub fn clip(self, framebuffer: &Framebuffer) -> Option<Self> {
        let clipped = Self {
            right: self.right.min(framebuffer.width),
            bottom: self.bottom.min(framebuffer.height),
            ..self
        };
        (clipped.left < clipped.right && clipped.top < clipped.bottom).then_some(clipped)
    }

    fn with(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

impl Framebuffer {
    pub fn whole(&self) -> Area {
        Area {
            left: 0,
            top: 0,
            right: self.width,
            bottom: self.height,
        }
    }

    /// Where a pixel is in the memory, and how many follow it there in the same row.
    fn place(&self, x: usize, y: usize) -> (usize, usize) {
        let x = x * 4;
        if !self.is_tiled {
            return (self.offset + y * self.pitch + x, self.pitch / 4);
        }
        let tile = y / TILE_ROWS * TILE_ROWS * self.pitch + x / TILE_ROW * TILE_ROW * TILE_ROWS;
        let at = tile + y % TILE_ROWS * TILE_ROW + x % TILE_ROW;
        (self.offset + at, (TILE_ROW - x % TILE_ROW) / 4)
    }
}

/// Adds areas to others, and does not let them become too many.
fn add(damage: &mut Vec<Area>, areas: &[Area], framebuffer: &Framebuffer) {
    for area in areas.iter().filter_map(|area| area.clip(framebuffer)) {
        if damage.len() < MOST_AREAS {
            damage.push(area);
        } else {
            let all = damage.drain(..).fold(area, Area::with);
            damage.push(all);
        }
    }
}

impl Picture {
    fn add(&mut self, areas: &[Area]) {
        add(&mut self.damage, areas, &self.framebuffer);
        self.wanted += 1;
    }
}

impl Place {
    fn picture_of(&mut self, id: usize) -> FsResult<Option<&mut Picture>> {
        if self.master != Some(id) {
            return Err(VfsError::PermissionDenied);
        }
        Ok(self.picture.as_mut())
    }
}

/// Lets an open file change the picture of a console, if no other one may.
pub fn become_master(number: usize, id: usize) -> FsResult<()> {
    let place = &mut PLACES.lock()[number];
    if *place.master.get_or_insert(id) != id {
        return Err(VfsError::Busy);
    }
    Ok(())
}

pub fn is_master(number: usize, id: usize) -> bool {
    PLACES.lock()[number].master == Some(id)
}

/// Whether a console has a picture in place of its text.
pub fn is_on(number: usize) -> bool {
    PLACES.lock()[number].picture.is_some()
}

/// Shows the text again, and lets others change the picture. Returns whether this file could.
pub fn leave(number: usize, id: usize) -> bool {
    let picture = {
        let place = &mut PLACES.lock()[number];
        if place.master != Some(id) {
            return false;
        }
        place.master = None;
        place.picture.take()
    };
    if picture.is_some() {
        ask(number);
    }
    true
}

/// Shows a picture, or the text if there is none. Returns what `is_shown` needs.
pub fn show(
    number: usize,
    id: usize,
    picture: Option<(Arc<Framebuffer>, usize, usize)>,
) -> FsResult<u64> {
    // The old one is dropped after the lock.
    let (_old, flip, wanted) = {
        let mut places = PLACES.lock();
        let place = &mut places[number];
        let old = place.picture_of(id)?;
        let (shown, wanted, flip) =
            old.map_or((0, 0, None), |old| (old.shown, old.wanted, old.flip.take()));
        let new = picture.map(|(framebuffer, left, top)| {
            let whole = framebuffer.whole();
            Picture {
                framebuffer,
                left,
                top,
                damage: alloc::vec![whole],
                wanted: wanted + 1,
                shown,
                flip: None,
            }
        });
        let old = core::mem::replace(&mut place.picture, new);
        (old, flip, wanted + 1)
    };
    ask(number);
    // Its program still waits for the answer.
    finish(flip, None);
    Ok(wanted)
}

/// The picture of a console, for the file that may change it.
pub fn current(number: usize, id: usize) -> Option<(Arc<Framebuffer>, usize, usize)> {
    let mut places = PLACES.lock();
    let picture = places[number].picture_of(id).ok()??;
    Some((picture.framebuffer.clone(), picture.left, picture.top))
}

/// Says which parts of a framebuffer are new. If it is not shown, the next flip to it needs them.
pub fn update(
    number: usize,
    id: usize,
    framebuffer: &Arc<Framebuffer>,
    areas: &[Area],
) -> FsResult<u64> {
    let wanted = {
        let mut places = PLACES.lock();
        let picture = places[number].picture_of(id)?;
        let mut reported = framebuffer.reported.lock();
        let reported = reported.get_or_insert_default();
        let Some(picture) =
            picture.filter(|picture| Arc::ptr_eq(&picture.framebuffer, framebuffer))
        else {
            add(reported, areas, framebuffer);
            return Ok(0);
        };
        picture.add(areas);
        picture.wanted
    };
    ask(number);
    Ok(wanted)
}

/// Shows another framebuffer in the place of the last one, and then tells `display`. While
/// another console is in front, this waits, and so does a program that draws one picture after
/// the other.
pub fn flip(
    number: usize,
    id: usize,
    framebuffer: Arc<Framebuffer>,
    display: Option<Weak<Display>>,
    user_data: u64,
) -> FsResult<()> {
    let (width, height) = super::surface().map_or((0, 0), |it| (it.width, it.height));
    let _old = {
        let mut places = PLACES.lock();
        let picture = places[number].picture_of(id)?.ok_or(VfsError::Busy)?;
        if picture.flip.is_some() {
            return Err(VfsError::Busy);
        }
        let fits = framebuffer.width >= picture.left + width
            && framebuffer.height >= picture.top + height;
        if !fits {
            return Err(VfsError::NoSpace);
        }
        // Without a wish for an answer it still counts as one until it is shown.
        picture.flip = Some(Flip {
            display: display.unwrap_or_default(),
            user_data,
        });
        // A program that draws into the same ones again knows best what is new.
        let reported = framebuffer.reported.lock().take();
        let reported = reported.unwrap_or_else(|| alloc::vec![framebuffer.whole()]);
        let old = core::mem::replace(&mut picture.framebuffer, framebuffer);
        picture.add(&reported);
        old
    };
    ask(number);
    Ok(())
}

/// Whether the screen shows a change, or does not have to, because the picture is gone or
/// another console is in front.
pub fn is_shown(number: usize, id: usize, wanted: u64) -> bool {
    if front() != number {
        return true;
    }
    let mut places = PLACES.lock();
    match places[number].picture_of(id) {
        Ok(Some(picture)) => picture.shown >= wanted,
        _ => true,
    }
}

/// Asks the thread to draw.
fn ask(number: usize) {
    if number == front() {
        HAS_CHANGED.store(true, Ordering::Release);
        super::wake();
    }
}

/// Brings what is new to the screen. Only the thread calls this.
pub(super) fn draw(number: usize, surface: &Surface) -> Way {
    let (framebuffer, left, top, mut areas, wanted, flip, id) = {
        let mut places = PLACES.lock();
        let place = &mut places[number];
        let (Some(picture), Some(id)) = (&mut place.picture, place.master) else {
            return Way::Text;
        };
        let mut areas = core::mem::take(&mut picture.damage);
        if ON_SCREEN.swap(number + 1, Ordering::Relaxed) != number + 1 {
            areas.clear();
            areas.push(picture.framebuffer.whole());
        }
        (
            Arc::clone(&picture.framebuffer),
            picture.left,
            picture.top,
            areas,
            picture.wanted,
            picture.flip.take(),
            id,
        )
    };
    let direct = match (left, top) {
        (0, 0) => screens::flip(&framebuffer, &areas),
        _ => None,
    };
    let shown_at = direct.map(screens::wait_for_flip);
    let was_direct = IS_DIRECT.swap(direct.is_some(), Ordering::Relaxed);
    if was_direct && direct.is_none() {
        // The picture of the kernel has nothing of this yet.
        areas.clear();
        areas.push(framebuffer.whole());
    }
    let is_complete = direct.is_some()
        || areas
            .iter()
            .all(|area| copy(&framebuffer, *area, (left, top), surface, number));
    if was_direct && direct.is_none() {
        screens::show_own();
    }
    let way = match direct {
        Some(_) => Way::Direct,
        None => Way::Copied,
    };
    {
        let mut places = PLACES.lock();
        // It can be another picture by now, and even that of another program.
        if places[number].master == Some(id)
            && let Some(picture) = &mut places[number].picture
        {
            if is_complete {
                picture.shown = picture.shown.max(wanted);
            } else {
                let whole = picture.framebuffer.whole();
                picture.damage.clear();
                picture.damage.push(whole);
                picture.flip = picture.flip.take().or(flip);
                return way;
            }
        }
    }
    finish(flip, shown_at);
    sched::notify(Event::Special(id));
    way
}

/// Tells the program, with the time and the number of the picture if the chip knows them.
fn finish(flip: Option<Flip>, shown_at: Option<(u64, u32)>) {
    if let Some(flip) = flip
        && let Some(display) = flip.display.upgrade()
    {
        display.finish_flip(flip.user_data, shown_at);
    }
}

/// Returns false if another console came to the front.
fn copy(
    framebuffer: &Framebuffer,
    area: Area,
    (left, top): (usize, usize),
    surface: &Surface,
    number: usize,
) -> bool {
    let mut pixels = [0u32; CHUNK];
    let first = area.left.max(left);
    let last = area.right.min(left + surface.width);
    for y in area.top.max(top)..area.bottom.min(top + surface.height) {
        if y % 16 == 0 && front() != number {
            return false;
        }
        let mut x = first;
        while x < last {
            let (at, len) = framebuffer.place(x, y);
            let pixels = &mut pixels[..CHUNK.min(last - x).min(len)];
            framebuffer.memory.read(at, pixels);
            surface.show_pixels(x - left, y - top, pixels);
            x += pixels.len();
        }
    }
    true
}

/// Text comes to the screen. Returns whether there was a picture, of which nothing should stay.
pub(super) fn leave_screen() -> bool {
    ON_SCREEN.swap(0, Ordering::Relaxed) != 0
}

/// The text is drawn, so the chip can show it.
pub(super) fn show_text() {
    if IS_DIRECT.swap(false, Ordering::Relaxed) {
        screens::show_own();
    }
}

pub fn self_test() -> bool {
    let Ok(memory) = SharedMemory::new(8192) else {
        return false;
    };
    let mut framebuffer = Framebuffer {
        memory,
        offset: 0,
        pitch: 64,
        is_tiled: false,
        width: 16,
        height: 100,
        sandbox: 0,
        reported: SpinLock::new(None),
    };
    let area = |left, top, right, bottom| Area {
        left,
        top,
        right,
        bottom,
    };
    let clips = area(4, 5, 99, 999).clip(&framebuffer) == Some(area(4, 5, 16, 100))
        && area(16, 0, 20, 4).clip(&framebuffer).is_none()
        && area(3, 4, 3, 9).clip(&framebuffer).is_none();
    let is_in_row = framebuffer.place(3, 2) == (140, 16);
    (framebuffer.pitch, framebuffer.is_tiled) = (1024, true);
    // The second tile of the second row of tiles, and there the third row
    let is_in_tile = framebuffer.place(130, 10) == (3 * 4096 + 2 * 512 + 8, 126);
    let mut picture = Picture {
        framebuffer: Arc::new(framebuffer),
        left: 0,
        top: 0,
        damage: Vec::new(),
        wanted: 0,
        shown: 0,
        flip: None,
    };
    for index in 0..=MOST_AREAS {
        picture.add(&[area(1, index, 2, index + 1)]);
    }
    let mut pixels = [1; 3];
    picture.framebuffer.memory.read(0, &mut pixels);
    clips
        && is_in_row
        && is_in_tile
        && picture.damage == [area(1, 0, 2, MOST_AREAS + 1)]
        && pixels == [0; 3]
        && PLACES.lock()[FIRST].master.is_none()
}
