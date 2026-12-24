//! The console: what the kernel and programs write, as a terminal on the screen.
//!
//! Writing only changes the grid of the terminal. A thread draws it, at most every 12 ms, so that
//! long outputs do not wait for the screen. Before this thread runs, and when the kernel stops,
//! the writers draw themselves.

mod font;
mod screen;
mod terminal;

use alloc::vec::Vec;
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    multiboot::FramebufferInfo,
    sched::{self, Event},
    sync::spinlock::{self, SpinLock},
};
pub use font::similar;
use screen::Screen;
pub use terminal::PALETTE;
use terminal::Terminal;

/// The time between two pictures.
const FRAME_NANOS: u64 = 12_000_000;
/// Messages of the kernel do not wake the thread, because they come from everywhere.
const LONGEST_NANOS: u64 = 250_000_000;

static WRITER: SpinLock<Writer> = SpinLock::new(Writer {
    terminal: None,
    early: Early {
        bytes: [0; EARLY],
        len: 0,
    },
});
/// Taken before `WRITER`, if both are needed.
static SCREEN: SpinLock<Option<Screen>> = SpinLock::new(None);
/// Something was written that the screen does not show.
static HAS_CHANGED: AtomicBool = AtomicBool::new(false);
/// Whether the thread draws.
static HAS_THREAD: AtomicBool = AtomicBool::new(false);

const EARLY: usize = 8192;

/// The text from before there was memory for a terminal.
struct Early {
    bytes: [u8; EARLY],
    len: usize,
}

struct Writer {
    terminal: Option<Terminal>,
    early: Early,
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
        match &mut self.terminal {
            Some(terminal) => terminal.write_str(text),
            None => self.early.write_str(text),
        }
    }
}

/// Sets up the screen that the firmware or the boot loader has left, and shows what was written
/// so far.
pub fn init(info: Option<FramebufferInfo>) {
    let screen = Screen::new(info.as_ref());
    let (rows, columns) = screen.size();
    let mut terminal = Terminal::new(rows, columns);
    {
        let mut writer = WRITER.lock();
        let _ = terminal.write_str(writer.early.text());
        writer.terminal = Some(terminal);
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
        if HAS_CHANGED.load(Ordering::Acquire) {
            draw();
            sched::pause(FRAME_NANOS);
        }
    }
}

/// The other CPUs have stopped, and the thread with them.
pub fn draw_without_thread() {
    HAS_THREAD.store(false, Ordering::Release);
    draw();
}

/// Does not wait for the thread, in case that nothing runs any more.
pub fn draw_now() {
    draw();
}

fn changed() {
    HAS_CHANGED.store(true, Ordering::Release);
    if !HAS_THREAD.load(Ordering::Acquire) || spinlock::is_panicking() {
        draw();
    }
}

fn draw() {
    let row_count = {
        let mut screen = SCREEN.lock();
        let Some(screen) = screen.as_mut() else {
            // There is no memory yet, and only computers with VGA show anything.
            screen::show_early(WRITER.lock().early.text());
            return;
        };
        HAS_CHANGED.store(false, Ordering::Release);
        let writer = WRITER.lock();
        let Some(terminal) = &writer.terminal else {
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
    let _ = match &mut writer.terminal {
        Some(terminal) if !spinlock::is_panicking() => terminal.write_message(args),
        _ => writer.write_fmt(args),
    };
    drop(writer);
    changed();
}

/// Shows what a program writes, and returns what the terminal answers. `returns` is whether a new
/// line also starts at the left.
pub fn write_text(text: &str, returns: bool) -> Vec<u8> {
    let replies = {
        let mut writer = WRITER.lock();
        if let Some(terminal) = &mut writer.terminal {
            terminal.returns_at_line_end = returns;
        }
        let _ = writer.write_str(text);
        // Messages of the kernel can come at any time.
        writer.terminal.as_mut().map_or(Vec::new(), |terminal| {
            terminal.returns_at_line_end = true;
            terminal.take_replies()
        })
    };
    changed();
    replies
}

/// Draws the end of what a program has written, without waiting for the next time.
pub fn wake() {
    if HAS_THREAD.load(Ordering::Acquire) {
        sched::notify(Event::Screen);
    }
}

/// Whether programs want other sequences for the cursor keys.
pub fn has_application_keys() -> bool {
    let writer = WRITER.lock();
    let terminal = writer.terminal.as_ref();
    terminal.is_some_and(|terminal| terminal.has_application_keys)
}

/// Makes the screen empty and forgets all settings of programs.
pub fn reset() {
    if let Some(terminal) = &mut WRITER.lock().terminal {
        terminal.reset();
    }
    changed();
}

/// Sets the pixels of the upper left corner, in rows of 16, from red, green, and blue.
pub fn write_pixels(bytes: &[u8]) {
    if let Some(screen) = SCREEN.lock().as_ref() {
        screen.write_pixels(bytes);
    }
}

pub fn self_test() -> Result<(), &'static str> {
    if !font::self_test() || !crate::drivers::vga::self_test() {
        return Err("the font");
    }
    terminal::self_test()
}
