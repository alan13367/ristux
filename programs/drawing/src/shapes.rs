//! Areas with round corners, shadows, and icons.

use std::{collections::HashMap, rc::Rc};

use tiny_skia::{FillRule, LineCap, LineJoin, Mask, Path, PathBuilder, Stroke, Transform};

use crate::{
    geometry::Rect,
    icons::ICONS,
    paint::{Picture, over},
    text::{Shape, draw_shape, fade},
};

/// The distance from the edge of an area with round corners, which is negative inside.
pub(crate) fn distance(area: Rect, radius: f32, x: i32, y: i32) -> f32 {
    let half = (area.width as f32 / 2.0, area.height as f32 / 2.0);
    let center = (area.x as f32 + half.0, area.y as f32 + half.1);
    let across = (x as f32 + 0.5 - center.0).abs() - half.0 + radius;
    let along = (y as f32 + 0.5 - center.1).abs() - half.1 + radius;
    across.max(0.0).hypot(along.max(0.0)) + across.max(along).min(0.0) - radius
}

fn row_of(picture: &mut Picture, y: i32, from: i32, to: i32) -> &mut [u32] {
    let start = y as usize * picture.width as usize;
    &mut picture.pixels[start + from as usize..start + to as usize]
}

fn cover(pixel: &mut u32, color: u32, part: f32) {
    let part = (part.clamp(0.0, 1.0) * 255.0).round() as u8;
    if part > 0 {
        *pixel = over(fade(color, part), *pixel);
    }
}

/// Fills an area. The colors are already multiplied with their opacity.
pub fn fill(picture: &mut Picture, clip: Rect, area: Rect, radius: f32, color: u32) {
    let radius = radius
        .min(area.width.min(area.height) as f32 / 2.0)
        .max(0.0);
    let clip = clip.intersection(picture.area());
    let Some(part) = clip.and_then(|clip| clip.intersection(area)) else {
        return;
    };
    let edge = radius.ceil() as i32;
    for y in part.y..part.bottom() {
        let is_corner = y < area.y + edge || y >= area.bottom() - edge;
        let (left, right) = match is_corner {
            true => (area.x + edge, area.right() - edge),
            false => (area.x, area.right()),
        };
        let left = left.clamp(part.x, part.right());
        let right = right.clamp(left, part.right());
        let middle = row_of(picture, y, left, right);
        match color >> 24 {
            0xff => middle.fill(color),
            _ => middle
                .iter_mut()
                .for_each(|pixel| *pixel = over(color, *pixel)),
        }
        for x in (part.x..left).chain(right..part.right()) {
            let part = 0.5 - distance(area, radius, x, y);
            cover(&mut row_of(picture, y, x, x + 1)[0], color, part);
        }
    }
}

/// Draws the edge of an area, inside of it.
pub fn frame(
    picture: &mut Picture,
    clip: Rect,
    area: Rect,
    radius: f32,
    thickness: f32,
    color: u32,
) {
    let radius = radius
        .min(area.width.min(area.height) as f32 / 2.0)
        .max(0.0);
    let clip = clip.intersection(picture.area());
    let Some(part) = clip.and_then(|clip| clip.intersection(area)) else {
        return;
    };
    let edge = (radius.max(thickness)).ceil() as i32 + 1;
    for y in part.y..part.bottom() {
        let is_side = y >= area.y + edge && y < area.bottom() - edge;
        let mut x = part.x;
        while x < part.right() {
            // Nothing of the edge is in the middle.
            if is_side && x >= area.x + edge && x < area.right() - edge {
                x = area.right() - edge;
                continue;
            }
            let distance = distance(area, radius, x, y);
            let covered = (0.5 - distance).min(distance + thickness + 0.5);
            cover(&mut row_of(picture, y, x, x + 1)[0], color, covered);
            x += 1;
        }
    }
}

/// Darkens what is around an area, up to `size` pixels from it.
pub fn shadow(picture: &mut Picture, clip: Rect, area: Rect, radius: f32, size: i32, color: u32) {
    let all = Rect::new(
        area.x - size,
        area.y - size,
        area.width + 2 * size,
        area.height + 2 * size,
    );
    let clip = clip.intersection(picture.area());
    let Some(part) = clip.and_then(|clip| clip.intersection(all)) else {
        return;
    };
    for y in part.y..part.bottom() {
        for (pixel, x) in row_of(picture, y, part.x, part.right())
            .iter_mut()
            .zip(part.x..)
        {
            let distance = distance(area, radius, x, y);
            if distance > -1.0 {
                let left = 1.0 - (distance / size as f32).clamp(0.0, 1.0);
                cover(pixel, color, left * left);
            }
        }
    }
}

/// The shadow that a window throws, to be stretched around it, and a thin line at its edge. It
/// reaches `size` pixels further than the window on each side, and nothing of it is inside.
pub fn window_shadow(radius: i32, size: i32, opacity: f32, line: u32) -> Picture {
    let side = 2 * (radius + size) + 1;
    let mut picture = Picture::new(side + 2 * size, side + 2 * size);
    let window = Rect::new(size, size, side, side);
    // The light comes from above.
    let down = size / 5;
    let thrown = Rect::new(size, size + down, side, side);
    let width = picture.width;
    for y in 0..picture.height {
        for x in 0..width {
            let outside = distance(window, radius as f32, x, y);
            if outside <= -1.0 {
                continue;
            }
            let reach = (size - down) as f32;
            let far = (distance(thrown, radius as f32, x, y) / reach).clamp(0.0, 1.0);
            let pixel = &mut picture.pixels[(y * width + x) as usize];
            cover(pixel, 0xff00_0000, opacity * (1.0 - far).powi(2));
            cover(pixel, line, 1.0 - (outside - 0.5).abs());
        }
    }
    picture
}

/// Colors that go over into each other from the top to the bottom, as red, green, and blue.
pub fn gradient(width: i32, height: i32, top: u32, bottom: u32) -> Picture {
    blend(width, height, top, bottom, &[])
}

/// The same, with soft lights in two corners. One has the color of the top, and the other one has
/// a color of its own.
pub fn lit_gradient(width: i32, height: i32, top: u32, bottom: u32, light: u32) -> Picture {
    let colors = |color: u32| [16, 8, 0].map(|shift| (color >> shift & 0xff) as f32);
    // More of the same color, and not more white.
    let brighter = colors(top).map(|part| (part * 1.5 + 12.0).min(255.0));
    let lights = [
        Light {
            place: (0.16, 0.08),
            size: 0.62,
            strength: 0.75,
            color: brighter,
        },
        Light {
            place: (0.86, 1.0),
            size: 0.6,
            strength: 0.48,
            color: colors(light),
        },
    ];
    blend(width, height, top, bottom, &lights)
}

struct Light {
    /// In parts of the width and of the height.
    place: (f32, f32),
    /// How far it reaches, in parts of the width.
    size: f32,
    strength: f32,
    color: [f32; 3],
}

fn blend(width: i32, height: i32, top: u32, bottom: u32, lights: &[Light]) -> Picture {
    let mut picture = Picture::new(width, height);
    picture.is_opaque = true;
    let last = (height - 1).max(1) as f32;
    // This pattern hides the steps between colors.
    const PATTERN: [[f32; 4]; 4] = [
        [0.0, 8.0, 2.0, 10.0],
        [12.0, 4.0, 14.0, 6.0],
        [3.0, 11.0, 1.0, 9.0],
        [15.0, 7.0, 13.0, 5.0],
    ];
    for (y, row) in picture.pixels.chunks_mut(width.max(1) as usize).enumerate() {
        let part = y as f32 / last;
        let base = [16, 8, 0].map(|shift| {
            let value = |color: u32| (color >> shift & 0xff) as f32;
            value(top) + (value(bottom) - value(top)) * part
        });
        let steps = PATTERN[y % 4].map(|step| (step + 0.5) / 16.0);
        let pixel_of = |color: [f32; 3], step: f32| {
            let [red, green, blue] = color.map(|part| (part + step).min(255.0) as u32);
            0xff00_0000 | red << 16 | green << 8 | blue
        };
        if lights.is_empty() {
            let colors = steps.map(|step| pixel_of(base, step));
            let pixels = row.iter_mut().zip(colors.iter().cycle());
            pixels.for_each(|(pixel, color)| *pixel = *color);
            continue;
        }
        let (width, height) = (width.max(1) as f32, height as f32);
        for (x, pixel) in row.iter_mut().enumerate() {
            let mut color = base;
            for light in lights {
                let reach = light.size * width;
                let across = (x as f32 - light.place.0 * width) / reach;
                let along = (y as f32 - light.place.1 * height) / reach;
                // Like a bell, but without anything that is slow.
                let near = (1.0 - across * across - along * along).max(0.0);
                let share = near * near * light.strength;
                for (part, wanted) in color.iter_mut().zip(light.color) {
                    *part += (wanted - *part) * share;
                }
            }
            *pixel = pixel_of(color, steps[x % 4]);
        }
    }
    picture
}

/// Draws icons, and remembers their shapes.
#[derive(Default)]
pub struct Icons(HashMap<(&'static str, i32), Rc<Shape>>);

/// The lines and curves of an icon, for the size of 24.
pub(crate) fn path_of(commands: &str) -> Option<Path> {
    let mut path = PathBuilder::new();
    let mut rest = commands;
    while let Some(kind) = rest.chars().next() {
        let end = rest[1..].find(|it: char| it.is_ascii_uppercase());
        let end = end.map_or(rest.len(), |end| end + 1);
        let mut numbers = rest[1..end].split(' ').map(|number| number.parse().ok());
        let mut next = || numbers.next().flatten().unwrap_or(0.0);
        match kind {
            'M' => path.move_to(next(), next()),
            'L' => path.line_to(next(), next()),
            'C' => path.cubic_to(next(), next(), next(), next(), next(), next()),
            _ => path.close(),
        }
        rest = &rest[end..];
    }
    path.finish()
}

fn shape_of(commands: &str, size: i32) -> Option<Shape> {
    let scale = size as f32 / 24.0;
    let pen = Stroke {
        // Thin lines in small icons, because they are only gray otherwise.
        width: 2.0 * (18.0 / size as f32).clamp(0.75, 1.0),
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    let path = path_of(commands)?.stroke(&pen, scale)?;
    let mut mask = Mask::new(size as u32, size as u32)?;
    let scale = Transform::from_scale(scale, scale);
    mask.fill_path(&path, FillRule::Winding, true, scale);
    Some(Shape {
        left: 0,
        top: 0,
        width: size as usize,
        covered: mask.take(),
        colors: Vec::new(),
    })
}

/// The name of an icon as it is in the table. There is one for names that are not known.
pub fn icon(name: &str) -> &'static str {
    let find = |name| ICONS.binary_search_by_key(&name, |(name, _)| *name).ok();
    let number = find(name).or_else(|| find("app-window")).unwrap_or(0);
    ICONS[number].0
}

impl Icons {
    pub fn draw(
        &mut self,
        picture: &mut Picture,
        clip: Rect,
        name: &'static str,
        size: i32,
        place: (i32, i32),
        color: u32,
    ) {
        let shape = self.0.entry((name, size)).or_insert_with(|| {
            let number = ICONS.binary_search_by_key(&name, |(name, _)| *name);
            let commands = number.map_or("", |number| ICONS[number].1);
            Rc::new(shape_of(commands, size.clamp(1, 512)).unwrap_or_default())
        });
        draw_shape(picture, clip, shape, place, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: u32 = 0xffff_ffff;

    #[test]
    fn corners_are_round() {
        let mut picture = Picture::new(20, 20);
        let all = picture.area();
        fill(&mut picture, all, Rect::new(2, 2, 16, 16), 5.0, WHITE);
        let at = |picture: &Picture, x: usize, y: usize| picture.pixels[y * 20 + x];
        assert_eq!((at(&picture, 2, 2), at(&picture, 17, 17)), (0, 0));
        assert_eq!((at(&picture, 2, 10), at(&picture, 10, 2)), (WHITE, WHITE));
        assert_eq!((at(&picture, 1, 10), at(&picture, 18, 10)), (0, 0));
        let edge = at(&picture, 3, 3) >> 24;
        assert!(edge > 0 && edge < 255, "{edge}");
        // The same from all sides.
        assert_eq!(at(&picture, 3, 3), at(&picture, 16, 16));
    }

    #[test]
    fn frames_are_empty_inside() {
        let mut picture = Picture::new(20, 20);
        let all = picture.area();
        frame(&mut picture, all, all, 4.0, 1.0, WHITE);
        let count = picture.pixels.iter().filter(|it| **it == WHITE).count();
        assert_eq!(count, 4 * 12);
        assert_eq!(picture.pixels[5 * 20 + 5], 0);
        // Half of it is drawn when only half may change.
        let mut half = Picture::new(20, 20);
        frame(&mut half, Rect::new(0, 0, 10, 20), all, 4.0, 1.0, WHITE);
        let is_left = |at: usize| at % 20 < 10;
        for (at, pixel) in half.pixels.iter().enumerate() {
            let expected = if is_left(at) { picture.pixels[at] } else { 0 };
            assert_eq!(*pixel, expected);
        }
    }

    #[test]
    fn all_icons_can_be_drawn() {
        for (name, commands) in ICONS {
            for size in [16, 24, 48] {
                let shape = shape_of(commands, size).unwrap();
                let ink: usize = shape.covered.iter().map(|it| usize::from(*it)).sum();
                let part = ink as f32 / 255.0 / (size * size) as f32;
                assert!((0.01..0.6).contains(&part), "{name} {part}");
            }
        }
        assert!(ICONS.is_sorted_by_key(|(name, _)| *name));
        assert_eq!((icon("wifi"), icon("nothing")), ("wifi", "app-window"));
    }

    #[test]
    fn colors_go_over_into_each_other() {
        let lit = lit_gradient(200, 100, 0x202020, 0x202020, 0x0000ff);
        let at = |x: usize, y: usize| lit.pixels[y * 200 + x];
        let blue = |x: usize, y: usize| at(x, y) & 0xff;
        assert!(lit.pixels.iter().all(|it| it >> 24 == 0xff));
        assert!(blue(32, 8) > blue(70, 99) && blue(184, 88) > blue(70, 99));
        assert!(blue(184, 88) > at(184, 88) >> 16 & 0xff);
        let picture = gradient(4, 101, 0x000000, 0x640000);
        assert!(picture.pixels[..4].iter().all(|it| *it == 0xff00_0000));
        let middle = &picture.pixels[50 * 4..][..4];
        assert!(middle.iter().all(|it| it >> 16 & 0xff == 50));
    }
}
