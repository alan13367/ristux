//! Drawing. The compositor makes a list of what is on the screen, from the bottom to the top, and
//! a `Painter` draws it. This one uses the processor; one for a graphics card gets the same list.
//!
//! A pixel is `0xAARRGGBB`, and its colors are already multiplied with its opacity.

use std::rc::Rc;

use crate::geometry::{Point, Rect, Region};

#[derive(Clone, Debug, Default)]
pub struct Picture {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
    /// Nothing below it can be seen.
    pub is_opaque: bool,
}

impl Picture {
    pub fn new(width: i32, height: i32) -> Self {
        let (width, height) = (width.max(0), height.max(0));
        Self {
            width,
            height,
            pixels: vec![0; width as usize * height as usize],
            is_opaque: false,
        }
    }

    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }
}

pub enum Content {
    Color(u32),
    /// A part of a picture, from this pixel on, which has the size of the area.
    Picture(Rc<Picture>, Point),
}

pub struct Item {
    pub area: Rect,
    pub content: Content,
}

impl Item {
    pub fn picture(picture: &Rc<Picture>, place: Point) -> Self {
        Self {
            area: picture.area().moved(place),
            content: Content::Picture(Rc::clone(picture), Point::default()),
        }
    }

    fn is_opaque(&self) -> bool {
        match &self.content {
            Content::Color(color) => color >> 24 == 0xff,
            Content::Picture(picture, _) => picture.is_opaque,
        }
    }
}

/// Where a painter draws.
pub struct Canvas<'a> {
    pub width: i32,
    pub height: i32,
    /// How many pixels are from one row to the next.
    pub row: usize,
    pub pixels: &'a mut [u32],
}

impl Canvas<'_> {
    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    fn part(&mut self, y: i32, area: Rect) -> &mut [u32] {
        let start = (area.y + y) as usize * self.row + area.x as usize;
        &mut self.pixels[start..start + area.width as usize]
    }
}

pub trait Painter {
    /// Draws the parts of the items that are in `damage`.
    fn paint(&mut self, canvas: &mut Canvas, items: &[Item], damage: &Region);
}

pub struct CpuPainter;

impl Painter for CpuPainter {
    fn paint(&mut self, canvas: &mut Canvas, items: &[Item], damage: &Region) {
        let mut damage = damage.clone();
        damage.clip(canvas.area());
        // From the top, to find out what can be seen of each. Nothing is drawn below something
        // opaque.
        let mut visible = Vec::new();
        for item in items.iter().rev() {
            if damage.is_empty() {
                break;
            }
            let mut parts = damage.clone();
            parts.clip(item.area);
            if parts.is_empty() {
                continue;
            }
            if item.is_opaque() {
                damage.remove(item.area);
            }
            visible.push((item, parts));
        }
        for (item, parts) in visible.iter().rev() {
            for part in parts.rects() {
                draw(canvas, item, *part);
            }
        }
    }
}

fn draw(canvas: &mut Canvas, item: &Item, part: Rect) {
    match &item.content {
        Content::Color(color) if item.is_opaque() => {
            (0..part.height).for_each(|y| canvas.part(y, part).fill(*color));
        }
        Content::Color(color) => {
            for y in 0..part.height {
                canvas
                    .part(y, part)
                    .iter_mut()
                    .for_each(|pixel| *pixel = over(*color, *pixel));
            }
        }
        Content::Picture(picture, from) => {
            let from = part.place() - item.area.place() + *from;
            let wanted = Rect::at(from, (part.width, part.height));
            // Whoever made the list may have been wrong about the size.
            let Some(source) = picture.area().intersection(wanted) else {
                return;
            };
            let part = source.moved(part.place() - from);
            for y in 0..part.height {
                let start = (source.y + y) as usize * picture.width as usize + source.x as usize;
                let source = &picture.pixels[start..start + source.width as usize];
                let target = canvas.part(y, part);
                if picture.is_opaque {
                    target.copy_from_slice(source);
                } else {
                    let pixels = target.iter_mut().zip(source);
                    pixels.for_each(|(pixel, new)| *pixel = over(*new, *pixel));
                }
            }
        }
    }
}

/// One pixel over another. Works on two colors at a time, and the compiler makes that eight.
#[inline(always)]
pub fn over(top: u32, bottom: u32) -> u32 {
    const HALF: u32 = 0x00ff_00ff;
    let rest = 255 - (top >> 24);
    let scale = |pair: u32| {
        // This is the rounded division by 255.
        let product = pair * rest + 0x0080_0080;
        (product + (product >> 8 & HALF)) >> 8 & HALF
    };
    let low = scale(bottom & HALF);
    let high = scale(bottom >> 8 & HALF) << 8;
    // A program may send colors that are brighter than their opacity allows.
    add_bytes(top, low | high)
}

#[inline(always)]
fn add_bytes(a: u32, b: u32) -> u32 {
    const HALF: u32 = 0x00ff_00ff;
    let add = |a: u32, b: u32| {
        let sum = (a & HALF) + (b & HALF);
        let carry = sum >> 8 & 0x0001_0001;
        (sum | (carry * 0xff)) & HALF
    };
    add(a, b) | add(a >> 8, b >> 8) << 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_mix_like_exact_ones() {
        for alpha in 0..=255u32 {
            for below in (0..=255).step_by(5) {
                let above = alpha / 2;
                let top = alpha << 24 | above << 16 | above;
                let exact = f64::from(above) + f64::from(below * (255 - alpha)) / 255.0;
                let mixed = over(top, 0xff00_0000 | below << 16 | below);
                assert_eq!(mixed & 0xff, exact.round() as u32, "{alpha} {below}");
                assert_eq!(mixed >> 24, 255);
                assert_eq!(mixed >> 16 & 0xff, mixed & 0xff);
            }
        }
        assert_eq!(over(0x10ff_ffff, 0xffff_ffff), 0xffff_ffff);
    }

    #[test]
    fn only_damage_is_drawn_and_the_top_wins() {
        let mut pixels = vec![7; 100];
        let mut canvas = Canvas {
            width: 10,
            height: 10,
            row: 10,
            pixels: &mut pixels,
        };
        let picture = Rc::new(Picture {
            pixels: vec![0xff00_00ff; 4],
            is_opaque: true,
            ..Picture::new(2, 2)
        });
        let items = [
            Item {
                area: Rect::new(0, 0, 10, 10),
                content: Content::Color(0xff11_1111),
            },
            Item::picture(&picture, Point::new(1, 1)),
            Item::picture(&picture, Point::new(9, 9)),
        ];
        let mut damage = Region::default();
        damage.add(Rect::new(0, 0, 3, 2));
        damage.add(Rect::new(9, 9, 50, 50));
        CpuPainter.paint(&mut canvas, &items, &damage);
        assert_eq!(pixels[..4], [0xff11_1111, 0xff11_1111, 0xff11_1111, 7]);
        assert_eq!(pixels[10..14], [0xff11_1111, 0xff00_00ff, 0xff00_00ff, 7]);
        assert_eq!((pixels[21], pixels[99]), (7, 0xff00_00ff));
    }
}
