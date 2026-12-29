//! The consoles: what the kernel and programs write, as terminals on the screen.
//!
//! There are several, and one of them is in front. The kernel writes to the first one.
//!
//! Writing only changes the grid of the terminal. A thread draws it, at most every 12 ms, so that
//! long outputs do not wait for the screen. Before this thread runs, and when the kernel stops,
//! the writers draw themselves.

mod font;
pub mod picture;
mod screen;

use alloc::vec::Vec;
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    drivers::{framebuffer::Surface, screens},
    multiboot::FramebufferInfo,
    sched::{self, Event},
    sync::spinlock::{self, SpinLock},
};
use ristux_terminal::Terminal;
pub use ristux_terminal::{PALETTE, similar};
use picture::Way;
use screen::Screen;

/// The time between two pictures.
const FRAME_NANOS: u64 = 12_000_000;
/// The same if a program shows pictures, 60 in a second.
const PICTURE_NANOS: u64 = 16_666_667;
/// Messages of the kernel do not wake the thread, because they come from everywhere.
const LONGEST_NANOS: u64 = 250_000_000;

/// How many consoles there are. The first six have a login, then there is one for a desktop, and
/// one where the system asks whether something may be done as root.
pub const COUNT: usize = 8;
/// The one for messages of the kernel and for the serial port.
pub const FIRST: usize = 0;

static WRITER: SpinLock<Writer> = SpinLock::new(Writer {
    terminals: [const { None }; COUNT],
    size: (0, 0),
    early: Early {
        bytes: [0; EARLY],
        len: 0,
    },
});
/// Taken before `WRITER`, if both are needed.
static SCREEN: SpinLock<Option<Screen>> = SpinLock::new(None);
/// Something was written that the screen does not show.
static HAS_CHANGED: AtomicBool = AtomicBool::new(false);
/// The console that the screen shows and that gets the keys.
static FRONT: AtomicUsize = AtomicUsize::new(FIRST);
/// Whether the thread draws.
static HAS_THREAD: AtomicBool = AtomicBool::new(false);

const EARLY: usize = 8192;

/// The text from before there was memory for a terminal.
struct Early {
    bytes: [u8; EARLY],
    len: usize,
}

struct Writer {
    /// The first exists as soon as there is memory, and the others when somebody uses them.
    terminals: [Option<Terminal>; COUNT],
    /// Rows and columns of the screen.
    size: (usize, usize),
    early: Early,
}

impl Writer {
    /// The terminal of a console, unless there is no memory yet.
    fn terminal(&mut self, number: usize) -> Option<&mut Terminal> {
        let (rows, columns) = self.size;
        let terminal = self.terminals.get_mut(number)?;
        if terminal.is_none() && rows > 0 {
            *terminal = Some(Terminal::new(rows, columns));
        }
        terminal.as_mut()
    }
}

impl Write for Early {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = &mut self.bytes[self.len..];
        let count = text.floor_char_boundary(room.len());
        room[..count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        Ok(())
    }
}

impl Early {
    fn text(&self) -> &str {
        str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl Write for Writer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        match self.terminal(FIRST) {
            Some(terminal) => terminal.write_str(text),
            None => self.early.write_str(text),
        }
    }
}

/// Where the picture of the firmware is in physical memory, or 0 if there is none.
static FIRMWARE_ADDRESS: AtomicUsize = AtomicUsize::new(0);

pub fn firmware_address() -> Option<usize> {
    let address = FIRMWARE_ADDRESS.load(Ordering::Relaxed);
    (address != 0).then_some(address)
}

/// Sets up the screen that the firmware or the boot loader has left, and shows what was written
/// so far.
pub fn init(info: Option<FramebufferInfo>) {
    if let Some(info) = &info {
        FIRMWARE_ADDRESS.store(info.addr as usize, Ordering::Relaxed);
    }
    let screen = Screen::new(info.as_ref());
    let (rows, columns) = screen.size();
    let mut terminal = Terminal::new(rows, columns);
    {
        let mut writer = WRITER.lock();
        let _ = terminal.write_str(writer.early.text());
        writer.size = (rows, columns);
        writer.terminals[FIRST] = Some(terminal);
    }
    let description = screen.description();
    let works = screen.self_test();
    *SCREEN.lock() = Some(screen);
    changed();
    crate::println!("{}", description);
    match works {
        Some(true) => crate::println!("Framebuffer console self-test passed"),
        Some(false) => crate::println!(
            "Framebuffer console self-test FAILED: video memory does not read back."
        ),
        None => {}
    }
}

/// Continues on another surface, because the picture has another size now. The terminals get as
/// many rows and columns as fit.
pub fn use_surface(surface: Surface) {
    let screen = Screen::on(Some(surface));
    let (rows, columns) = screen.size();
    let _old = {
        let mut current = SCREEN.lock();
        let mut writer = WRITER.lock();
        writer.size = (rows, columns);
        for terminal in writer.terminals.iter_mut().flatten() {
            terminal.resize(rows, columns);
        }
        current.replace(screen)
    };
    // A picture of a program is drawn as a whole then.
    picture::leave_screen();
    changed();
    wake();
}

/// From now on a thread draws.
pub fn start() {
    HAS_THREAD.store(sched::start_server(serve), Ordering::Release);
}

extern "C" fn serve(_: usize) {
    loop {
        let deadline = crate::time::uptime_nanos() + LONGEST_NANOS;
        let _ = sched::wait_without_signals(&[Event::Screen], Some(deadline), || {
            HAS_CHANGED.load(Ordering::Acquire).then_some(())
        });
        crate::messages::tell();
        screens::tend();
        if !HAS_CHANGED.swap(false, Ordering::AcqRel) {
            continue;
        }
        let start = crate::time::uptime_nanos();
        let surface = surface();
        match surface.map_or(Way::Text, |surface| picture::draw(front(), &surface)) {
            // It has already waited.
            Way::Direct => {}
            Way::Copied => {
                // Pictures come evenly, however long it takes to copy one.
                let passed = crate::time::uptime_nanos().saturating_sub(start);
                sched::pause(PICTURE_NANOS.saturating_sub(passed));
            }
            Way::Text => {
                draw();
                sched::pause(FRAME_NANOS);
            }
        }
    }
}

/// The other CPUs have stopped, and the thread with them.
pub fn draw_without_thread() {
    HAS_THREAD.store(false, Ordering::Release);
    draw_now();
}

/// Shows the messages of the kernel, and does not wait for the thread, in case that nothing runs
/// any more.
pub fn draw_now() {
    FRONT.store(FIRST, Ordering::Release);
    draw();
}

/// The number of the console in front, from 0.
pub fn front() -> usize {
    FRONT.load(Ordering::Acquire)
}

/// Brings a console to the front. Returns whether it was behind. An interrupt may do this.
pub fn show(number: usize) -> bool {
    if number >= COUNT || FRONT.swap(number, Ordering::AcqRel) == number {
        return false;
    }
    changed();
    wake();
    true
}

/// The same, but only if a certain one is in front. Gives the one that is there if it is another.
pub fn show_instead_of(before: usize, number: usize) -> Result<(), usize> {
    if number < COUNT {
        FRONT.compare_exchange(before, number, Ordering::AcqRel, Ordering::Acquire)?;
        changed();
        wake();
    }
    Ok(())
}

fn changed() {
    HAS_CHANGED.store(true, Ordering::Release);
    if spinlock::is_panicking() {
        draw_now();
    } else if !HAS_THREAD.load(Ordering::Acquire) {
        draw();
    }
}

/// The screen in pixels, if it has any.
pub fn surface() -> Option<Surface> {
    SCREEN.lock().as_ref()?.surface()
}

/// Draws the text of the console in front.
fn draw() {
    if picture::leave_screen()
        && let Some(surface) = surface()
    {
        if let Some(screen) = SCREEN.lock().as_mut() {
            screen.forget();
        }
        surface.clear();
    }
    let row_count = {
        let mut screen = SCREEN.lock();
        let Some(screen) = screen.as_mut() else {
            // There is no memory yet, and only computers with VGA show anything.
            screen::show_early(WRITER.lock().early.text());
            return;
        };
        // `HAS_CHANGED` stays as it is: since the thread has looked at it, somebody may have asked
        // for a picture.
        let mut writer = WRITER.lock();
        let Some(terminal) = writer.terminal(front()) else {
            return;
        };
        screen.prepare(terminal.cells(), terminal.cursor());
        terminal.rows
    };
    // Interrupts can happen between the lines.
    for row in 0..row_count {
        if let Some(screen) = SCREEN.lock().as_mut() {
            screen.draw_row(row);
        }
    }
    picture::show_text();
}

/// How many rows and columns there are, and the size of the screen in pixels.
pub fn size() -> [u16; 4] {
    let size = SCREEN.lock().as_ref().map(|screen| {
        let ((rows, columns), (width, height)) = (screen.size(), screen.pixels());
        [rows, columns, width, height]
    });
    size.unwrap_or([25, 80, 0, 0])
        .map(|number| u16::try_from(number).unwrap_or(u16::MAX))
}

pub fn write_fmt(args: fmt::Arguments<'_>) {
    let mut writer = WRITER.lock();
    let _ = match writer.terminal(FIRST) {
        Some(terminal) if !spinlock::is_panicking() => terminal.write_message(args),
        _ => writer.write_fmt(args),
    };
    drop(writer);
    changed();
}

/// Shows what a program writes to a console, and returns what the terminal answers. `returns` is
/// whether a new line also starts at the left.
pub fn write_text(number: usize, text: &str, returns: bool) -> Vec<u8> {
    let replies = {
        let mut writer = WRITER.lock();
        let Some(terminal) = writer.terminal(number) else {
            return Vec::new();
        };
        terminal.returns_at_line_end = returns;
        let _ = terminal.write_str(text);
        // Messages of the kernel can come at any time.
        terminal.returns_at_line_end = true;
        terminal.take_replies()
    };
    if number == front() {
        changed();
    }
    replies
}

/// Draws the end of what a program has written, without waiting for the next time.
pub fn wake() {
    if HAS_THREAD.load(Ordering::Acquire) {
        sched::notify(Event::Screen);
    }
}

/// Whether the programs on a console want other sequences for the cursor keys.
pub fn has_application_keys(number: usize) -> bool {
    let writer = WRITER.lock();
    let terminal = writer.terminals.get(number).and_then(Option::as_ref);
    terminal.is_some_and(|terminal| terminal.modes.has_application_keys)
}

/// Makes the first console empty and forgets all settings of programs.
pub fn reset() {
    if let Some(terminal) = WRITER.lock().terminal(FIRST) {
        terminal.reset();
    }
    changed();
}

pub fn self_test() -> Result<(), &'static str> {
    if !font::self_test() || !crate::drivers::vga::self_test() {
        return Err("the font");
    }
    if !picture::self_test() {
        return Err("the pictures of programs");
    }
    ristux_terminal::self_test()
}
