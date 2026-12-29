//! Shows a part of the screen larger, around the pointer.

use crate::{
    geometry::{Point, Rect},
    paint::{Canvas, Picture},
};

/// The part that is seen. The pointer stays where it would be without it, so that it reaches all
/// edges.
fn part(size: (i32, i32), pointer: Point, zoom: i32) -> Rect {
    let (width, height) = (size.0 / zoom, size.1 / zoom);
    let start = |at: i32, whole: i32, part: i32| (at - at / zoom).clamp(0, whole - part);
    Rect::new(
        start(pointer.x, size.0, width),
        start(pointer.y, size.1, height),
        width,
        height,
    )
}

pub fn magnify(whole: &Picture, canvas: &mut Canvas, pointer: Point, zoom: i32) {
    let part = part((whole.width, whole.height), pointer, zoom);
    let (zoom, width) = (zoom as usize, canvas.width as usize);
    let mut line = vec![0; width];
    for y in 0..canvas.height as usize {
        let from = (part.y as usize + y / zoom).min(whole.height as usize - 1);
        if y % zoom == 0 {
            let start = from * whole.width as usize;
            let row = &whole.pixels[start..start + whole.width as usize];
            let mut pixels = row[part.x as usize..].iter();
            for group in line.chunks_mut(zoom) {
                // The last pixels are the rest of a division.
                let pixel = pixels.next().or(row.last()).copied().unwrap_or_default();
                group.fill(pixel);
            }
        }
        let start = y * canvas.row;
        canvas.pixels[start..start + width].copy_from_slice(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_stays_and_reaches_the_edges() {
        let mut whole = Picture::new(7, 5);
        for (index, pixel) in whole.pixels.iter_mut().enumerate() {
            *pixel = index as u32;
        }
        for (x, y) in [(0, 0), (3, 2), (6, 4)] {
            for zoom in [2, 3, 5] {
                let mut pixels = vec![99; 8 * 5];
                let mut canvas = Canvas {
                    place: None,
                    width: 7,
                    height: 5,
                    row: 8,
                    pixels: &mut pixels,
                };
                magnify(&whole, &mut canvas, Point::new(x, y), zoom);
                let is_new = |(index, pixel): (usize, &u32)| (index % 8 == 7) == (*pixel == 99);
                assert!(pixels.iter().enumerate().all(is_new));
                assert_eq!(
                    pixels[(y * 8 + x) as usize],
                    (y * 7 + x) as u32,
                    "{x} {zoom}"
                );
            }
        }
    }
}
