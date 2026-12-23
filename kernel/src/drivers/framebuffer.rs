//! Linear framebuffer set up by the firmware or boot loader.
//!
//! It mirrors the text console (`drivers::vga`), which is the only output a PC
//! without a serial port or VGA text mode has. `/dev/fb0` writes go to the same
//! surface.

use core::ptr;

use crate::{
    drivers::font,
    memory::paging::{self, DeviceMemory},
    multiboot::FramebufferInfo,
    sync::spinlock::SpinLock,
};

const FRAMEBUFFER_TYPE_RGB: u8 = 1;
const GLYPH_WIDTH: usize = 8;
const GLYPH_HEIGHT: usize = 16;
const COLUMNS: usize = 80;
const ROWS: usize = 25;
const CELLS: usize = COLUMNS * ROWS;

/// The 16 VGA text colors as 0xRRGGBB.
const PALETTE: [u32; 16] = [
    0x000000, 0x0000aa, 0x00aa00, 0x00aaaa, 0xaa0000, 0xaa00aa, 0xaa5500, 0xaaaaaa, 0x555555,
    0x5555ff, 0x55ff55, 0x55ffff, 0xff5555, 0xff55ff, 0xffff55, 0xffffff,
];

static SURFACE: SpinLock<Option<Surface>> = SpinLock::new(None);
/// What the screen shows, so that only changed cells are drawn. Separate from
/// `Surface`, which moves through the boot stack.
static SHOWN: SpinLock<[Option<Cell>; CELLS]> = SpinLock::new([None; CELLS]);

/// One character cell: ASCII byte and VGA color attribute.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cell {
    pub ascii: u8,
    pub color: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FramebufferStats {
    pub width: usize,
    pub height: usize,
    pub bits_per_pixel: usize,
    pub scale: usize,
}

#[derive(Clone, Copy)]
struct Channel {
    shift: u8,
    bits: u8,
}

struct Surface {
    base: usize,
    pitch: usize,
    width: usize,
    height: usize,
    bytes_per_pixel: usize,
    red: Channel,
    green: Channel,
    blue: Channel,
    scale: usize,
    left: usize,
    top: usize,
}

impl Channel {
    fn pack(self, value: u8) -> u32 {
        let value = u32::from(value);
        let scaled = if self.bits >= 8 {
            value << (self.bits - 8).min(24)
        } else {
            value >> (8 - self.bits)
        };
        scaled << self.shift
    }
}

impl Surface {
    fn new(info: &FramebufferInfo) -> Option<Self> {
        let bytes_per_pixel = usize::from(info.bpp).div_ceil(8);
        let (width, height) = (info.width as usize, info.height as usize);
        let pitch = info.pitch as usize;
        if info.buffer_type != FRAMEBUFFER_TYPE_RGB
            || !(3..=4).contains(&bytes_per_pixel)
            || width == 0
            || height == 0
            || pitch < width * bytes_per_pixel
            || [
                info.red_field_position,
                info.green_field_position,
                info.blue_field_position,
            ]
            .iter()
            .any(|shift| *shift >= 32)
        {
            return None;
        }
        let base = paging::map_device(
            info.addr as usize,
            pitch * height,
            DeviceMemory::WriteCombining,
        )
        .ok()?;
        let scale = (width / (COLUMNS * GLYPH_WIDTH))
            .min(height / (ROWS * GLYPH_HEIGHT))
            .max(1);
        Some(Self {
            base,
            pitch,
            width,
            height,
            bytes_per_pixel,
            red: Channel {
                shift: info.red_field_position,
                bits: info.red_mask_size,
            },
            green: Channel {
                shift: info.green_field_position,
                bits: info.green_mask_size,
            },
            blue: Channel {
                shift: info.blue_field_position,
                bits: info.blue_mask_size,
            },
            scale,
            left: width.saturating_sub(COLUMNS * GLYPH_WIDTH * scale) / 2,
            top: height.saturating_sub(ROWS * GLYPH_HEIGHT * scale) / 2,
        })
    }

    fn pack(&self, rgb: u32) -> u32 {
        self.red.pack((rgb >> 16) as u8)
            | self.green.pack((rgb >> 8) as u8)
            | self.blue.pack(rgb as u8)
    }

    fn pixel_address(&self, x: usize, y: usize) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| self.base + y * self.pitch + x * self.bytes_per_pixel)
    }

    fn write_pixel(&self, x: usize, y: usize, value: u32) {
        let Some(address) = self.pixel_address(x, y) else {
            return;
        };
        unsafe {
            if self.bytes_per_pixel == 4 {
                ptr::write_volatile(address as *mut u32, value);
            } else {
                for (index, byte) in value.to_le_bytes().iter().take(3).enumerate() {
                    ptr::write_volatile((address + index) as *mut u8, *byte);
                }
            }
        }
    }

    fn read_pixel(&self, x: usize, y: usize) -> Option<u32> {
        let address = self.pixel_address(x, y)?;
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().take(self.bytes_per_pixel).enumerate() {
            *byte = unsafe { ptr::read_volatile((address + index) as *const u8) };
        }
        Some(u32::from_le_bytes(bytes))
    }

    fn clear(&self) {
        for y in 0..self.height {
            for x in 0..self.width {
                self.write_pixel(x, y, 0);
            }
        }
    }

    fn draw_cell(&self, index: usize, cell: Cell) {
        let glyph = match cell.ascii {
            ascii @ font::FIRST..=font::LAST => font::GLYPHS[(ascii - font::FIRST) as usize],
            _ => [0, 0x3c, 0x3c, 0x3c, 0x3c, 0x3c, 0x3c, 0],
        };
        let foreground = self.pack(PALETTE[usize::from(cell.color & 0x0f)]);
        let background = self.pack(PALETTE[usize::from(cell.color >> 4)]);
        let left = self.left + index % COLUMNS * GLYPH_WIDTH * self.scale;
        let top = self.top + index / COLUMNS * GLYPH_HEIGHT * self.scale;
        // Font rows are drawn twice to turn 8x8 glyphs into 8x16 cells.
        for y in 0..GLYPH_HEIGHT * self.scale {
            let bits = glyph[y / (2 * self.scale)];
            for x in 0..GLYPH_WIDTH * self.scale {
                let lit = bits & (1 << (x / self.scale)) != 0;
                self.write_pixel(left + x, top + y, if lit { foreground } else { background });
            }
        }
    }

    fn present(&self, cells: impl Iterator<Item = Cell>, cursor: Option<usize>) {
        let mut shown = SHOWN.lock();
        for (index, mut cell) in cells.take(CELLS).enumerate() {
            if cursor == Some(index) {
                cell.color = cell.color.rotate_left(4);
            }
            if shown[index] != Some(cell) {
                self.draw_cell(index, cell);
                shown[index] = Some(cell);
            }
        }
    }

    /// Draws one character cell and reads it back from video memory. The console
    /// must not have drawn anything yet.
    fn self_test(&self) -> bool {
        self.draw_cell(
            0,
            Cell {
                ascii: b'#',
                color: 0x0f,
            },
        );
        let glyph = font::GLYPHS[(b'#' - font::FIRST) as usize];
        let white = self.pack(0xffffff);
        let mask = if self.bytes_per_pixel == 4 {
            u32::MAX
        } else {
            0x00ff_ffff
        };
        (0..GLYPH_WIDTH).all(|x| {
            let expected = if glyph[0] & (1 << x) != 0 { white } else { 0 };
            self.read_pixel(self.left + x * self.scale, self.top) == Some(expected & mask)
        })
    }
}

pub fn init(info: Option<FramebufferInfo>) {
    let Some(surface) = info.as_ref().and_then(Surface::new) else {
        crate::println!("No linear framebuffer; the console uses VGA text mode.");
        return;
    };
    surface.clear();
    let verified = surface.self_test();
    let (width, height, bits) = (surface.width, surface.height, surface.bytes_per_pixel * 8);
    *SURFACE.lock() = Some(surface);
    super::vga::use_framebuffer();
    crate::println!("Framebuffer console: {}x{}x{}.", width, height, bits);
    if verified {
        crate::println!("Framebuffer console self-test passed");
    } else {
        crate::println!("Framebuffer console self-test FAILED: video memory does not read back.");
    }
}

pub fn stats() -> Option<FramebufferStats> {
    SURFACE.lock().as_ref().map(|surface| FramebufferStats {
        width: surface.width,
        height: surface.height,
        bits_per_pixel: surface.bytes_per_pixel * 8,
        scale: surface.scale,
    })
}

/// Shows the text console. Does nothing without a framebuffer.
pub fn present(cells: impl Iterator<Item = Cell>, cursor: Option<usize>) {
    if let Some(surface) = SURFACE.lock().as_ref() {
        surface.present(cells, cursor);
    }
}

/// Handles writes to `/dev/fb0`: RGB triples for a 16-pixel-wide corner patch.
pub fn write_bytes(bytes: &[u8]) -> usize {
    if let Some(surface) = SURFACE.lock().as_ref() {
        for (index, color) in bytes.chunks_exact(3).take(64).enumerate() {
            let rgb = u32::from_be_bytes([0, color[0], color[1], color[2]]);
            surface.write_pixel(index % 16, index / 16, surface.pack(rgb));
        }
    }
    bytes.len()
}
