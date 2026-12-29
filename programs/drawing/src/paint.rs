//! Drawing. The compositor makes a list of what is on the screen, from the bottom to the top, and
//! a `Painter` draws it. This one uses the processor; one for a graphics card gets the same list.
//!
//! A pixel is `0xAARRGGBB`, and its colors are already multiplied with its opacity.

use std::rc::Rc;

use crate::{
    geometry::{Point, Rect, Region},
    pixels::{Pixels, Place},
    shapes::distance,
    text::fade,
};

#[derive(Clone, Debug, Default)]
pub struct Picture {
    pub width: i32,
    pub height: i32,
    pub pixels: Pixels,
    /// Nothing below it can be seen.
    pub is_opaque: bool,
}

impl Picture {
    pub fn new(width: i32, height: i32) -> Self {
        let (width, height) = (width.max(0), height.max(0));
        Self {
            width,
            height,
            pixels: Pixels::new(width as usize * height as usize),
            is_opaque: false,
        }
    }

    pub fn area(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    /// To draw into it.
    pub fn canvas(&mut self) -> Canvas<'_> {
        Canvas {
            width: self.width,
            height: self.height,
            row: self.width as usize,
            place: self.pixels.place(self.width),
            pixels: &mut self.pixels,
        }
    }
}

pub enum Content {
    Color(u32),
    /// A part of a picture, from this pixel on, which has the size of the area.
    Picture(Rc<Picture>, Point),
    /// A picture with a middle row and a middle column that repeat until it fills the area.
    Stretched(Rc<Picture>),
}

pub struct Item {
    pub area: Rect,
    pub content: Content,
    /// The window that this belongs to, whose two lower corners are round, and their radius.
    pub rounded: Option<(Rect, i32)>,
}

impl Item {
    pub fn new(area: Rect, content: Content) -> Self {
        Self {
            area,
            content,
            rounded: None,
        }
    }

    pub fn picture(picture: &Rc<Picture>, place: Point) -> Self {
        let content = Content::Picture(Rc::clone(picture), Point::default());
        Self::new(picture.area().moved(place), content)
    }

    /// The squares with the round corners, or nothing.
    pub fn corners(&self) -> [Rect; 2] {
        self.rounded.map_or_else(Default::default, |(window, radius)| {
            let y = window.bottom() - radius;
            [window.x, window.right() - radius].map(|x| Rect::new(x, y, radius, radius))
        })
    }

    pub fn is_opaque(&self) -> bool {
        match &self.content {
            Content::Color(color) => color >> 24 == 0xff,
            Content::Picture(picture, _) => picture.is_opaque,
            Content::Stretched(_) => false,
        }
    }
}

/// Where a painter draws.
pub struct Canvas<'a> {
    pub width: i32,
    pub height: i32,
    /// How many pixels are from one row to the next.
    pub row: usize,
    /// Where a graphics card finds the pixels, if it can.
    pub place: Option<Place>,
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

    /// Whether the graphics card failed, so that the processor does all the work now.
    fn is_broken(&self) -> bool {
        false
    }
}

/// What can be seen of each item, from the bottom to the top. Nothing is drawn below something
/// opaque.
pub fn visible<'a>(items: &'a [Item], damage: &Region, area: Rect) -> Vec<(&'a Item, Region)> {
    let mut damage = damage.clone();
    damage.clip(area);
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
            // What is below the corners can be seen.
            let mut hidden = Region::default();
            hidden.add(item.area);
            item.corners().into_iter().for_each(|it| hidden.remove(it));
            hidden.rects().iter().for_each(|it| damage.remove(*it));
        }
        visible.push((item, parts));
    }
    visible.reverse();
    visible
}

/// How much a pixel in a round corner of a window covers, up to 255.
pub fn covered(window: Rect, radius: i32, x: i32, y: i32) -> u8 {
    let covered = 0.5 - distance(window, radius as f32, x, y);
    (covered.clamp(0.0, 1.0) * 255.0).round() as u8
}

pub struct CpuPainter;

impl Painter for CpuPainter {
    fn paint(&mut self, canvas: &mut Canvas, items: &[Item], damage: &Region) {
        for (item, parts) in &visible(items, damage, canvas.area()) {
            let corners = item.corners();
            for part in parts.rects() {
                let mut rest = Region::default();
                rest.add(*part);
                for corner in corners {
                    rest.remove(corner);
                    if let Some(part) = corner.intersection(*part) {
                        draw_corner(canvas, item, part);
                    }
                }
                rest.rects().iter().for_each(|it| draw(canvas, item, *it));
            }
        }
    }
}

/// Draws a part in which the edge of a window bends.
fn draw_corner(canvas: &mut Canvas, item: &Item, part: Rect) {
    let (Content::Picture(picture, from), Some((window, radius))) = (&item.content, item.rounded)
    else {
        return draw(canvas, item, part);
    };
    if picture.pixels.is_foreign() {
        return;
    }
    let from = *from - item.area.place();
    for y in part.y..part.bottom() {
        for x in part.x..part.right() {
            let source = Point::new(x, y) + from;
            if !picture.area().contains(source) {
                continue;
            }
            let mut color = picture.pixels[(source.y * picture.width + source.x) as usize];
            if picture.is_opaque {
                // Programs can leave anything there.
                color |= 0xff00_0000;
            }
            let covered = covered(window, radius, x, y);
            let pixel = &mut canvas.part(y, Rect::new(x, 0, 1, 1))[0];
            *pixel = over(fade(color, covered), *pixel);
        }
    }
}

/// Where a place in a stretched length comes from.
fn stretched(place: i32, length: i32, original: i32) -> i32 {
    let half = (original / 2).min(length / 2);
    if place < half {
        place
    } else if place >= length - half {
        original - (length - place)
    } else {
        original / 2
    }
}

fn draw(canvas: &mut Canvas, item: &Item, part: Rect) {
    match &item.content {
        // Only a graphics card can read it, and there is one as long as there are such pictures.
        Content::Picture(picture, _) if picture.pixels.is_foreign() => {}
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
        Content::Stretched(picture) => {
            // Between these, all pixels of a row are the same.
            let half = (picture.width / 2).min(item.area.width / 2);
            let left = (item.area.x + half).clamp(part.x, part.right());
            let right = (item.area.right() - half).clamp(left, part.right());
            for y in 0..part.height {
                let row = stretched(part.y + y - item.area.y, item.area.height, picture.height);
                let start = (row * picture.width) as usize;
                let source = &picture.pixels[start..start + picture.width as usize];
                let target = canvas.part(y, part);
                let (from, to) = ((left - part.x) as usize, (right - part.x) as usize);
                let color = source[picture.width as usize / 2];
                if color != 0 {
                    let middle = target[from..to].iter_mut();
                    middle.for_each(|pixel| *pixel = over(color, *pixel));
                }
                for x in (0..from).chain(to..part.width as usize) {
                    let place = part.x + x as i32 - item.area.x;
                    let new = source[stretched(place, item.area.width, picture.width) as usize];
                    target[x] = over(new, target[x]);
                }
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

    /// Draws all of 40 times 40 pixels, and then all of it again in small parts.
    fn draw_twice(items: &[Item]) -> Vec<u32> {
        let mut results = [1, 7].map(|parts| {
            let mut pixels = vec![0xff00_0000; 1600];
            let mut canvas = Canvas {
                width: 40,
                height: 40,
                row: 40,
                place: None,
                pixels: &mut pixels,
            };
            for part in 0..parts * parts {
                let mut damage = Region::default();
                let size = (40 + parts - 1) / parts;
                damage.add(Rect::new(part % parts * size, part / parts * size, size, size));
                CpuPainter.paint(&mut canvas, items, &damage);
            }
            pixels
        });
        assert_eq!(results[0], results[1]);
        std::mem::take(&mut results[0])
    }

    #[test]
    fn lower_corners_are_round_and_show_what_is_below() {
        let window = Rect::new(4, 4, 30, 30);
        let picture = Rc::new(Picture {
            pixels: vec![0x0000_00ff; 900].into(),
            is_opaque: true,
            ..Picture::new(30, 30)
        });
        let mut item = Item::picture(&picture, window.place());
        item.rounded = Some((window, 10));
        let below = Item::new(Rect::new(0, 0, 40, 40), Content::Color(0xffff_0000));
        let pixels = draw_twice(&[below, item]);
        let at = |x: usize, y: usize| pixels[y * 40 + x];
        assert_eq!((at(4, 4), at(33, 4)), (0x0000_00ff, 0x0000_00ff));
        assert_eq!((at(4, 33), at(33, 33)), (0xffff_0000, 0xffff_0000));
        // Between the corners it is copied, and in them mixed.
        assert_eq!((at(18, 33), at(8, 29)), (0x0000_00ff, 0xff00_00ff));
        assert!((4..14).any(|x| at(x, 33) & 0xff != 0 && at(x, 33) & 0xff != 0xff));
    }

    #[test]
    fn stretched_pictures_keep_their_corners() {
        let pixels = (1..=9).map(|it| 0xff00_0000 | it).collect();
        let picture = Rc::new(Picture {
            pixels,
            ..Picture::new(3, 3)
        });
        let area = Rect::new(2, 3, 20, 10);
        let pixels = draw_twice(&[Item::new(area, Content::Stretched(picture))]);
        let at = |x: usize, y: usize| pixels[y * 40 + x] & 0xff;
        assert_eq!([at(1, 3), at(2, 3), at(10, 3), at(21, 3)], [0, 1, 2, 3]);
        assert_eq!([at(2, 8), at(10, 8), at(21, 8), at(22, 8)], [4, 5, 6, 0]);
        assert_eq!([at(2, 12), at(20, 12), at(21, 12), at(2, 13)], [7, 8, 9, 0]);
    }

    #[test]
    fn only_damage_is_drawn_and_the_top_wins() {
        let mut pixels = vec![7; 100];
        let mut canvas = Canvas {
            width: 10,
            height: 10,
            row: 10,
            place: None,
            pixels: &mut pixels,
        };
        let picture = Rc::new(Picture {
            pixels: vec![0xff00_00ff; 4].into(),
            is_opaque: true,
            ..Picture::new(2, 2)
        });
        let items = [
            Item::new(Rect::new(0, 0, 10, 10), Content::Color(0xff11_1111)),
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
