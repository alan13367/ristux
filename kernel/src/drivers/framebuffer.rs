//! Linear framebuffer set up by the firmware or boot loader.

use core::ptr;

use crate::{
    memory::paging::{self, DeviceMemory},
    multiboot::FramebufferInfo,
};

const FRAMEBUFFER_TYPE_RGB: u8 = 1;
/// The most pixels in one call of `draw_row`.
const WIDEST: usize = 32;

/// Where a color is in a pixel.
#[derive(Clone, Copy)]
struct Channel {
    shift: u8,
    bits: u8,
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

#[derive(Clone, Copy)]
pub struct Surface {
    base: usize,
    pitch: usize,
    pub width: usize,
    pub height: usize,
    bytes_per_pixel: usize,
    red: Channel,
    green: Channel,
    blue: Channel,
}

impl Surface {
    pub fn new(info: &FramebufferInfo) -> Option<Self> {
        let bytes_per_pixel = usize::from(info.bpp).div_ceil(8);
        let (width, height) = (info.width as usize, info.height as usize);
        let pitch = info.pitch as usize;
        let channel = |shift, bits| (shift < 32).then_some(Channel { shift, bits });
        if info.buffer_type != FRAMEBUFFER_TYPE_RGB
            || !(2..=4).contains(&bytes_per_pixel)
            || width < 320
            || height < 200
            || pitch < width * bytes_per_pixel
        {
            return None;
        }
        Some(Self {
            red: channel(info.red_field_position, info.red_mask_size)?,
            green: channel(info.green_field_position, info.green_mask_size)?,
            blue: channel(info.blue_field_position, info.blue_mask_size)?,
            base: paging::map_device(
                info.addr as usize,
                pitch * height,
                DeviceMemory::WriteCombining,
            )
            .ok()?,
            pitch,
            width,
            height,
            bytes_per_pixel,
        })
    }

    /// One with four bytes for a pixel: blue, green, red, and one that means nothing.
    ///
    /// # Safety
    /// All of it must be mapped for ever.
    pub unsafe fn at(base: usize, pitch: usize, width: usize, height: usize) -> Self {
        let channel = |shift| Channel { shift, bits: 8 };
        Self {
            base,
            pitch,
            width,
            height,
            bytes_per_pixel: 4,
            red: channel(16),
            green: channel(8),
            blue: channel(0),
        }
    }

    pub fn bits_per_pixel(&self) -> usize {
        self.bytes_per_pixel * 8
    }

    fn pack(&self, rgb: u32) -> u32 {
        self.red.pack((rgb >> 16) as u8)
            | self.green.pack((rgb >> 8) as u8)
            | self.blue.pack(rgb as u8)
    }

    /// The address of some pixels in a row, if they are all on the screen.
    fn address(&self, x: usize, y: usize, count: usize) -> Option<usize> {
        (x + count <= self.width && y < self.height)
            .then(|| self.base + y * self.pitch + x * self.bytes_per_pixel)
    }

    /// Draws up to 32 pixels, each with the color for its bit. The highest of the `width` bits is
    /// at the left.
    pub fn draw_row(&self, x: usize, y: usize, width: usize, bits: u32, colors: [u32; 2]) {
        let Some(address) = self.address(x, y, width).filter(|_| width <= WIDEST) else {
            return;
        };
        let colors = colors.map(|color| self.pack(color));
        let pixel = |index: usize| colors[(bits >> (width - 1 - index) & 1) as usize];
        // Whole rows at once, because each access to this memory takes long.
        if self.bytes_per_pixel == 4 {
            let mut row = [0u32; WIDEST];
            (0..width).for_each(|index| row[index] = pixel(index));
            // SAFETY: `address` checked that these pixels are in the mapped memory.
            unsafe { ptr::copy_nonoverlapping(row.as_ptr(), address as *mut u32, width) };
            return;
        }
        let mut row = [0u8; WIDEST * 4];
        let size = self.bytes_per_pixel;
        for index in 0..width {
            row[index * size..][..size].copy_from_slice(&pixel(index).to_le_bytes()[..size]);
        }
        // SAFETY: as above.
        unsafe { ptr::copy_nonoverlapping(row.as_ptr(), address as *mut u8, width * size) };
    }

    /// Shows pixels with 8 bits each for blue, green, and red.
    pub fn show_pixels(&self, x: usize, y: usize, pixels: &[u32]) {
        let Some(address) = self.address(x, y, pixels.len()) else {
            return;
        };
        let has_same_format = self.bytes_per_pixel == 4
            && [self.blue, self.green, self.red]
                .iter()
                .zip([0, 8, 16])
                .all(|(channel, shift)| (channel.shift, channel.bits) == (shift, 8));
        if has_same_format {
            // SAFETY: `address` checked that these pixels are in the mapped memory.
            unsafe {
                ptr::copy_nonoverlapping(pixels.as_ptr(), address as *mut u32, pixels.len());
            }
            return;
        }
        let size = self.bytes_per_pixel;
        for (index, part) in pixels.chunks(WIDEST).enumerate() {
            let mut row = [0u8; WIDEST * 4];
            for (place, pixel) in row.chunks_exact_mut(size).zip(part) {
                place.copy_from_slice(&self.pack(*pixel).to_le_bytes()[..size]);
            }
            let address = address + index * WIDEST * size;
            // SAFETY: as above.
            unsafe {
                ptr::copy_nonoverlapping(row.as_ptr(), address as *mut u8, part.len() * size)
            };
        }
    }

    fn read_pixel(&self, x: usize, y: usize) -> Option<u32> {
        let address = self.address(x, y, 1)?;
        let mut bytes = [0; 4];
        for (index, byte) in bytes.iter_mut().take(self.bytes_per_pixel).enumerate() {
            // SAFETY: as above.
            *byte = unsafe { ptr::read_volatile((address + index) as *const u8) };
        }
        Some(u32::from_le_bytes(bytes))
    }

    pub fn clear(&self) {
        for y in 0..self.height {
            // SAFETY: the rows are in the mapped memory.
            unsafe {
                let row = (self.base + y * self.pitch) as *mut u8;
                ptr::write_bytes(row, 0, self.width * self.bytes_per_pixel);
            }
        }
    }

    /// Draws a few pixels, reads them back, and removes them.
    pub fn self_test(&self) -> bool {
        const COLORS: [u32; 2] = [0x0000ff, 0xffffff];
        const BITS: u32 = 0b1011_0010;
        self.draw_row(8, 0, 8, BITS, COLORS);
        let is_right = (0..8).all(|index| {
            let color = COLORS[(BITS >> (7 - index) & 1) as usize];
            self.read_pixel(8 + index, 0) == Some(self.pack(color))
        });
        self.draw_row(8, 0, 8, 0, [0; 2]);
        is_right
    }
}
