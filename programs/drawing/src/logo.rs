//! The logo: an R whose bowl is the sign with which a shell asks for commands.
//!
//! `docs/images/logo.svg` has the same lines.

use tiny_skia::{FillRule, LineCap, LineJoin, Mask, Stroke, Transform};

use ristux_settings::identity::{DEEP, EMBER, PAPER, VERDIGRIS};

use crate::{
    geometry::Rect,
    paint::{Picture, over},
    shapes,
    text::fade,
};

/// The lines, in a square of this size.
const SIZE: f32 = 64.0;
const WIDTH: f32 = 8.5;
/// The stem and the leg, and the sign between them.
const LETTER: &str = "M18 13.5L18 50.5M35.4 42.4L47.4 50.5";
const SIGN: &str = "M30.5 13.5L45 23.25L30.5 33";
/// What the lines cover, so that the sign alone does not have an empty edge.
const EDGE: f32 = 9.25;
const CORNERS: f32 = 15.0;

const OPAQUE: u32 = 0xff00_0000;

/// Only the lines, without the room around them, in a square with this many pixels.
pub fn sign(size: i32, letter: u32) -> Picture {
    let mut picture = Picture::new(size, size);
    let scale = size as f32 / (SIZE - 2.0 * EDGE);
    // The letter is narrower than it is high.
    let left = (13.75 + 51.65 - (SIZE - 2.0 * EDGE)) / 2.0;
    draw(&mut picture, letter, scale, (-left, -EDGE));
    picture
}

/// The icon of the system, with a ground and round corners.
pub fn tile(size: i32) -> Picture {
    let ground = shapes::gradient(size, size, VERDIGRIS, DEEP);
    let mut picture = Picture::new(size, size);
    let scale = size as f32 / SIZE;
    let area = Rect::new(0, 0, size, size);
    for (index, (pixel, color)) in picture.pixels.iter_mut().zip(&ground.pixels).enumerate() {
        let (x, y) = (index as i32 % size, index as i32 / size);
        let inside = (0.5 - shapes::distance(area, CORNERS * scale, x, y)).clamp(0.0, 1.0);
        *pixel = fade(*color, (inside * 255.0).round() as u8);
    }
    draw(&mut picture, OPAQUE | PAPER, scale, (0.0, 0.0));
    picture
}

/// Very large and faint signs one after the other, for the background of the desktop. They are on
/// the right, because icons and windows begin on the left.
pub fn background(picture: &mut Picture) {
    const WHITE: u32 = 0xffff_ffff;
    const SIGNS: [(f32, f32); 3] = [(0.36, 0.024), (0.56, 0.032), (0.76, 0.042)];
    let (width, height) = (picture.width as f32, picture.height as f32);
    // The sign is 14.5 wide and 19.5 high, and reaches over both edges.
    let scale = height * 1.3 / 19.5;
    for (place, strength) in SIGNS {
        let moved = (width * place / scale - 30.5, height / 2.0 / scale - 23.25);
        let color = fade(WHITE, (strength * 255.0_f32).round() as u8);
        line(picture, SIGN, color, scale, moved, 2.7);
    }
}

fn draw(picture: &mut Picture, letter: u32, scale: f32, moved: (f32, f32)) {
    line(picture, LETTER, letter, scale, moved, WIDTH);
    line(picture, SIGN, OPAQUE | EMBER, scale, moved, WIDTH);
}

/// The color is multiplied with its opacity.
fn line(
    picture: &mut Picture,
    commands: &str,
    color: u32,
    scale: f32,
    moved: (f32, f32),
    width: f32,
) {
    let pen = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    let path = shapes::path_of(commands).and_then(|path| path.stroke(&pen, scale));
    let mask = Mask::new(picture.width.max(1) as u32, picture.height.max(1) as u32);
    let (Some(path), Some(mut mask)) = (path, mask) else {
        return;
    };
    let transform = Transform::from_translate(moved.0, moved.1).post_scale(scale, scale);
    mask.fill_path(&path, FillRule::Winding, true, transform);
    for (pixel, covered) in picture.pixels.iter_mut().zip(mask.data()) {
        if *covered > 0 {
            *pixel = over(fade(color, *covered), *pixel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_has_the_same_lines() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/images/logo.svg");
        let file = std::fs::read_to_string(path).unwrap();
        assert!(file.contains(LETTER) && file.contains(SIGN));
        assert!(file.contains(&ristux_settings::color_name(EMBER)));
    }

    #[test]
    fn the_sign_fills_its_square() {
        let picture = sign(64, 0xffff_ffff);
        let is_used = |x: i32, y: i32| picture.pixels[(y * 64 + x) as usize] != 0;
        assert!((0..64).any(|x| is_used(x, 0)) && (0..64).any(|x| is_used(x, 63)));
        assert!(!(0..64).any(|y| is_used(0, y)) && (0..64).any(|y| is_used(40, y)));
        let tile = tile(64);
        assert_eq!((tile.pixels[0], tile.pixels[63]), (0, 0));
        assert_eq!(tile.pixels[23 * 64 + 45], 0xff00_0000 | EMBER);
    }
}
