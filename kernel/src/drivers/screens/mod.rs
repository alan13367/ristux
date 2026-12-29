//! Graphics chips whose picture can get another size.
//!
//! Without a driver here, the screen stays as the firmware has set it up, and that is also what it
//! starts with. So a mistake in a driver never costs the picture of the start: only a program that
//! asks for another size runs any of this, and when that does not work the old size comes back.

mod bochs;
mod intel;

use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use intel::flips::Flip;
pub use intel::flips::{interrupt, show_own, wait as wait_for_flip};
use ristux_monitor::Edid;
pub use ristux_monitor::Mode;

use super::{framebuffer::Surface, pci::PciDevice};
use crate::{
    console::{
        self,
        picture::{Area, Framebuffer},
    },
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
};

pub use bochs::{DEVICE as BOCHS_DEVICE, VENDOR as BOCHS_VENDOR, start as start_bochs};
pub use intel::{DEVICES as INTEL_DEVICES, VENDOR as INTEL_VENDOR, start as start_intel};

/// What a driver does. A program waits for it, so it may sleep.
trait Chip: Send {
    /// What the monitor says about itself, or nothing if there is none that answers.
    fn monitor(&mut self) -> Vec<u8>;
    fn can_show(&self, mode: &Mode) -> bool;
    /// Changes the size. After an error, the picture is as it was before.
    fn show(&mut self, mode: &Mode, monitor: &Edid) -> Result<Surface, &'static str>;
    /// Sends the same picture again, to a monitor that may be another one.
    fn renew(&mut self, monitor: &Edid) -> Result<(), &'static str>;
    /// Shows a picture of a program from the next one on, without copying it. The program has drawn
    /// in these areas since the last time. Returns nothing if it has to be copied.
    fn flip(&mut self, _: &Framebuffer, _: &[Area]) -> Option<Flip> {
        None
    }
    fn can_flip(&self) -> bool {
        false
    }
    /// Wakes the codec in the chip, so that the controller for sound finds it.
    fn wake_codec(&mut self) -> Result<(), &'static str> {
        Err("this chip has no sound")
    }
    /// From now on, the monitor gets sound with each picture, if it can play it.
    fn open_sound(&mut self, _: &Edid) -> Option<Sink> {
        None
    }
    /// Whether a cable was plugged in, or a monitor turned on, since the last time.
    fn has_changed(&mut self) -> bool;
}

struct Screen {
    chip: Box<dyn Chip>,
    monitor: Edid,
    /// The one of the start first, then from large to small.
    modes: Vec<Mode>,
    now: Mode,
}

/// A monitor that plays sound.
#[derive(Clone)]
pub struct Sink {
    /// The port that it is at, counted from 0
    pub port: usize,
    pub name: String,
    /// More likely a TV, which has speakers, than a monitor
    pub is_large: bool,
}

/// The monitor that plays sound now, and how often that has changed. The driver for sound reads it, which
/// may not wait for the screen.
static SINK: SpinLock<(u32, Option<Sink>)> = SpinLock::new((0, None));

static SCREEN: Mutex<Option<Screen>> = Mutex::new(Rank::Screen, None);
static HAS_SCREEN: AtomicBool = AtomicBool::new(false);

/// What programs can know about the screen.
pub struct Description {
    /// The one that it has now first
    pub modes: Vec<Mode>,
    /// In millimeters, or 0.
    pub size: [u32; 2],
}

/// Where the firmware has put its picture, if it is in the memory of this device.
fn is_of(device: &PciDevice, bar: u8, len: usize) -> bool {
    let picture = console::firmware_address();
    let start = device.memory_bar(bar);
    start.is_some_and(|start| picture.is_some_and(|it| (start..start + len).contains(&it)))
}

/// Takes a chip that shows a picture of this size now.
fn add(mut chip: Box<dyn Chip>, (width, height): (usize, usize)) -> String {
    let monitor = Edid::parse(&chip.monitor()).unwrap_or_default();
    let modes = possible(&*chip, &monitor);
    let is_now = |mode: &&Mode| (mode.width(), mode.height()) == (width, height);
    let now = modes.iter().filter(is_now).min_by_key(|mode| mode.rate().abs_diff(60));
    let now = now.copied().unwrap_or_else(|| Mode::plain(width, height));
    let name = match monitor.name.as_str() {
        "" => String::from("a monitor without a name"),
        name => format!("\"{name}\""),
    };
    let best = modes.iter().max_by_key(|mode| (mode.width() * mode.height(), mode.rate()));
    if let Some(best) = best {
        crate::println!(
            "Screen: {} with {} sizes up to {}x{} at {} Hz.",
            name,
            modes.len(),
            best.width(),
            best.height(),
            best.rate()
        );
    }
    *SCREEN.lock() = Some(Screen {
        chip,
        monitor,
        modes,
        now,
    });
    HAS_SCREEN.store(true, Ordering::Release);
    name
}

fn possible(chip: &dyn Chip, monitor: &Edid) -> Vec<Mode> {
    let modes = monitor.modes.iter().filter(|mode| chip.can_show(mode));
    modes.copied().collect()
}

/// The sizes of the screen, or nothing if it has only the one of the firmware.
pub fn describe() -> Option<Description> {
    if !HAS_SCREEN.load(Ordering::Acquire) {
        return None;
    }
    let screen = SCREEN.lock();
    let screen = screen.as_ref()?;
    // Programs take the first one if nobody has chosen another.
    let mut modes = Vec::from([screen.now]);
    modes.extend(screen.modes.iter().filter(|mode| **mode != screen.now));
    Some(Description {
        modes,
        size: screen.monitor.size,
    })
}

/// Changes the size to one of the list.
pub fn show(width: usize, height: usize, rate: u32) -> Result<(), &'static str> {
    if !HAS_SCREEN.load(Ordering::Acquire) {
        return Err("the screen has only one size");
    }
    let mut screen = SCREEN.lock();
    let screen = screen.as_mut().ok_or("there is no screen")?;
    let is_it = |mode: &&Mode| (mode.width(), mode.height(), mode.rate()) == (width, height, rate);
    if is_it(&&screen.now) {
        return Ok(());
    }
    let mode = screen.modes.iter().find(is_it).copied();
    screen.change(mode.ok_or("the screen does not have this size")?)
}

impl Screen {
    fn change(&mut self, mode: Mode) -> Result<(), &'static str> {
        let (width, height, rate) = (mode.width(), mode.height(), mode.rate());
        let surface = self.chip.show(&mode, &self.monitor).inspect_err(|error| {
            crate::println!(
                "Screen: {}x{} at {} Hz does not work: {}.",
                width,
                height,
                rate,
                error
            );
        })?;
        self.now = mode;
        console::use_surface(surface);
        crate::tty::resize();
        crate::println!("Screen: {}x{} at {} Hz.", width, height, rate);
        Ok(())
    }
}

fn tell_sound(sink: Option<Sink>) {
    {
        let mut now = SINK.lock();
        *now = (now.0.wrapping_add(1), sink);
    }
    crate::sound::wake();
}

/// The monitor that plays sound, and a number that is another one after each change.
pub fn sink() -> (u32, Option<Sink>) {
    SINK.lock().clone()
}

/// Wakes the codec of the graphics chip, before the controller for sound looks for codecs. Returns whether
/// there is one.
pub fn wake_codec() -> bool {
    if !HAS_SCREEN.load(Ordering::Acquire) {
        return false;
    }
    let mut screen = SCREEN.lock();
    let result = screen.as_mut().map(|screen| screen.chip.wake_codec());
    result.is_some_and(|result| {
        result.inspect_err(|error| crate::println!("Screen: no sound: {}.", error)).is_ok()
    })
}

/// For tests: as if there was a TV with sound.
pub fn pretend_sound(port: usize) {
    tell_sound(Some(Sink {
        port,
        name: String::from("stand-in"),
        is_large: true,
    }));
}

/// The controller has found the codec, so the monitor gets sound from now on.
pub fn open_sound() {
    let mut screen = SCREEN.lock();
    if let Some(Screen { chip, monitor, .. }) = screen.as_mut() {
        tell_sound(chip.open_sound(monitor));
    }
}

/// Shows a picture of a program directly, if the chip can. `wait_for_flip` waits until it is seen.
pub fn flip(framebuffer: &Framebuffer, areas: &[Area]) -> Option<Flip> {
    if !HAS_SCREEN.load(Ordering::Acquire) {
        return None;
    }
    SCREEN.lock().as_mut()?.chip.flip(framebuffer, areas)
}

/// Whether programs should draw in several buffers that take turns, because they are not copied.
pub fn can_flip() -> bool {
    HAS_SCREEN.load(Ordering::Acquire)
        && SCREEN.lock().as_ref().is_some_and(|screen| screen.chip.can_flip())
}

/// Looks now and then whether there is another monitor. The thread of the consoles calls this.
pub fn tend() {
    if !HAS_SCREEN.load(Ordering::Acquire) {
        return;
    }
    let mut screen = SCREEN.lock();
    let Some(screen) = screen.as_mut() else {
        return;
    };
    if !screen.chip.has_changed() {
        return;
    }
    let Some(monitor) = Edid::parse(&screen.chip.monitor()) else {
        return;
    };
    screen.modes = possible(&*screen.chip, &monitor);
    let is_same = screen.monitor.name == monitor.name && screen.monitor.modes == monitor.modes;
    screen.monitor = monitor;
    // A TV that was off has forgotten how it gets the picture, so it is told again.
    if is_same || screen.modes.contains(&screen.now) {
        if let Err(error) = screen.chip.renew(&screen.monitor) {
            crate::println!("Screen: the picture does not come back: {}.", error);
        }
    } else if let Some(mode) = screen.modes.first().copied() {
        let _ = screen.change(mode);
    }
}
