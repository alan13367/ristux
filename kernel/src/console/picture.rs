//! Pictures that programs show in place of the text of a console.
//!
//! The memory of the screen is never given to a program. The thread that draws the text also
//! copies pictures, and only while their console is in front. So nobody can keep the screen, and
//! no program has to do anything when another console comes to the front.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{COUNT, FIRST, HAS_CHANGED, front};
use crate::{
    drivers::{display::Display, framebuffer::Surface},
    fs::{FsResult, VfsError},
    memory::address_space::SharedMemory,
    sched::{self, Event},
    sync::spinlock::SpinLock,
};

/// The most areas that are copied one by one.
const MOST_AREAS: usize = 16;
/// How many pixels go to the screen at once.
const CHUNK: usize = 256;

/// Four bytes for each pixel: blue, green, red, and one that means nothing.
pub struct Framebuffer {
    pub memory: Arc<SharedMemory>,
    /// Where the first pixel is, in bytes, and how far the rows are from each other. Both can be
    /// divided by 4.
    pub offset: usize,
    pub pitch: usize,
    pub width: usize,
    pub height: usize,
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
    /// Whether the program has said which parts are new since the last flip.
    is_reported: bool,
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

impl Area {
    fn clip(self, framebuffer: &Framebuffer) -> Option<Self> {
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
}

impl Picture {
    fn add(&mut self, areas: &[Area]) {
        let areas = areas.iter().filter_map(|area| area.clip(&self.framebuffer));
        for area in areas {
            if self.damage.len() < MOST_AREAS {
                self.damage.push(area);
            } else {
                let all = self.damage.drain(..).fold(area, Area::with);
                self.damage.push(all);
            }
        }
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
                is_reported: false,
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
    finish(flip);
    Ok(wanted)
}

/// The picture of a console, for the file that may change it.
pub fn current(number: usize, id: usize) -> Option<(Arc<Framebuffer>, usize, usize)> {
    let mut places = PLACES.lock();
    let picture = places[number].picture_of(id).ok()??;
    Some((picture.framebuffer.clone(), picture.left, picture.top))
}

/// Says which parts of a framebuffer are new. Nothing happens if it is not shown.
pub fn update(
    number: usize,
    id: usize,
    framebuffer: &Arc<Framebuffer>,
    areas: &[Area],
) -> FsResult<u64> {
    let wanted = {
        let mut places = PLACES.lock();
        let picture = places[number].picture_of(id)?;
        let Some(picture) =
            picture.filter(|picture| Arc::ptr_eq(&picture.framebuffer, framebuffer))
        else {
            return Ok(0);
        };
        picture.add(areas);
        picture.is_reported = true;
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
    let _old = {
        let mut places = PLACES.lock();
        let picture = places[number].picture_of(id)?.ok_or(VfsError::Busy)?;
        if picture.flip.is_some() {
            return Err(VfsError::Busy);
        }
        let fits = framebuffer.width >= picture.framebuffer.width
            && framebuffer.height >= picture.framebuffer.height;
        if !fits {
            return Err(VfsError::NoSpace);
        }
        // Without a wish for an answer it still counts as one until it is shown.
        picture.flip = Some(Flip {
            display: display.unwrap_or_default(),
            user_data,
        });
        let is_reported = core::mem::take(&mut picture.is_reported);
        let is_same = Arc::ptr_eq(&picture.framebuffer, &framebuffer);
        let whole = framebuffer.whole();
        let old = core::mem::replace(&mut picture.framebuffer, framebuffer);
        // A program that draws into the same one again knows best what is new.
        picture.add(if is_same && is_reported {
            &[]
        } else {
            core::slice::from_ref(&whole)
        });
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

/// Copies what is new to the screen. Only the thread calls this. Returns whether the console has
/// a picture.
pub(super) fn draw(number: usize, surface: &Surface) -> bool {
    let (framebuffer, left, top, areas, wanted, flip, id) = {
        let mut places = PLACES.lock();
        let place = &mut places[number];
        let (Some(picture), Some(id)) = (&mut place.picture, place.master) else {
            return false;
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
    let is_complete = areas
        .iter()
        .all(|area| copy(&framebuffer, *area, (left, top), surface, number));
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
                return true;
            }
        }
    }
    finish(flip);
    sched::notify(Event::Special(id));
    true
}

fn finish(flip: Option<Flip>) {
    if let Some(flip) = flip
        && let Some(display) = flip.display.upgrade()
    {
        display.finish_flip(flip.user_data);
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
            let pixels = &mut pixels[..CHUNK.min(last - x)];
            let at = framebuffer.offset + y * framebuffer.pitch + x * 4;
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

pub fn self_test() -> bool {
    let Ok(memory) = SharedMemory::new(8192) else {
        return false;
    };
    let framebuffer = Framebuffer {
        memory,
        offset: 0,
        pitch: 64,
        width: 16,
        height: 100,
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
    let mut picture = Picture {
        framebuffer: Arc::new(framebuffer),
        left: 0,
        top: 0,
        damage: Vec::new(),
        is_reported: false,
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
        && picture.damage == [area(1, 0, 2, MOST_AREAS + 1)]
        && pixels == [0; 3]
        && PLACES.lock()[FIRST].master.is_none()
}
