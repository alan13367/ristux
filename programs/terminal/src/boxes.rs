//! Lines and blocks that have to touch those in the next place. A font only draws them well for
//! the one height that its lines have.

use ristux_drawing::{
    geometry::Rect,
    paint::{Picture, over},
    text::fade,
};

/// How thick the lines from the middle are: to the left, up, to the right, and down.
type Arms = [u8; 4];

fn arms(character: char) -> Option<Arms> {
    const SINGLE: [(char, Arms); 38] = [
        ('─', [1, 0, 1, 0]),
        ('│', [0, 1, 0, 1]),
        ('┌', [0, 0, 1, 1]),
        ('┐', [1, 0, 0, 1]),
        ('└', [0, 1, 1, 0]),
        ('┘', [1, 1, 0, 0]),
        ('├', [0, 1, 1, 1]),
        ('┤', [1, 1, 0, 1]),
        ('┬', [1, 0, 1, 1]),
        ('┴', [1, 1, 1, 0]),
        ('┼', [1, 1, 1, 1]),
        ('━', [2, 0, 2, 0]),
        ('┃', [0, 2, 0, 2]),
        ('┏', [0, 0, 2, 2]),
        ('┓', [2, 0, 0, 2]),
        ('┗', [0, 2, 2, 0]),
        ('┛', [2, 2, 0, 0]),
        ('┣', [0, 2, 2, 2]),
        ('┫', [2, 2, 0, 2]),
        ('┳', [2, 0, 2, 2]),
        ('┻', [2, 2, 2, 0]),
        ('╋', [2, 2, 2, 2]),
        ('┝', [0, 1, 2, 1]),
        ('┠', [0, 2, 1, 2]),
        ('┥', [2, 1, 0, 1]),
        ('┨', [1, 2, 0, 2]),
        ('┯', [2, 0, 2, 1]),
        ('┷', [2, 1, 2, 0]),
        ('┿', [2, 1, 2, 1]),
        ('╂', [1, 2, 1, 2]),
        ('╴', [1, 0, 0, 0]),
        ('╵', [0, 1, 0, 0]),
        ('╶', [0, 0, 1, 0]),
        ('╷', [0, 0, 0, 1]),
        ('╸', [2, 0, 0, 0]),
        ('╹', [0, 2, 0, 0]),
        ('╺', [0, 0, 2, 0]),
        ('╻', [0, 0, 0, 2]),
    ];
    let found = SINGLE.iter().find(|(it, _)| *it == character);
    found.map(|(_, arms)| *arms)
}

/// Which quarters are full: upper left, upper right, lower left, and lower right.
const QUARTERS: [(char, [bool; 4]); 10] = [
    ('▖', [false, false, true, false]),
    ('▗', [false, false, false, true]),
    ('▘', [true, false, false, false]),
    ('▙', [true, false, true, true]),
    ('▚', [true, false, false, true]),
    ('▛', [true, true, true, false]),
    ('▜', [true, true, false, true]),
    ('▝', [false, true, false, false]),
    ('▞', [false, true, true, false]),
    ('▟', [false, true, true, true]),
];

struct Pen<'a> {
    picture: &'a mut Picture,
    clip: Rect,
    color: u32,
}

impl Pen<'_> {
    fn fill(&mut self, area: Rect) {
        self.fill_with(area, self.color);
    }

    fn fill_with(&mut self, area: Rect, color: u32) {
        let clip = self.clip.intersection(self.picture.area());
        let Some(area) = clip.and_then(|clip| clip.intersection(area)) else {
            return;
        };
        for y in area.y..area.bottom() {
            let start = y as usize * self.picture.width as usize + area.x as usize;
            let row = &mut self.picture.pixels[start..start + area.width as usize];
            row.iter_mut()
                .for_each(|pixel| *pixel = over(color, *pixel));
        }
    }
}

/// Draws a character that fills its place. Returns whether it is one.
pub fn draw(picture: &mut Picture, clip: Rect, place: Rect, character: char, color: u32) -> bool {
    if !('─'..='▟').contains(&character) {
        return false;
    }
    let mut pen = Pen {
        picture,
        clip,
        color,
    };
    let Rect {
        x,
        y,
        width,
        height,
    } = place;
    let light = (width / 8).max(1);
    if let Some(arms) = arms(character) {
        let thick = |arm: u8| light * i32::from(arm);
        let middle = (x + width / 2, y + height / 2);
        // The lines end where the thickest crossing one does.
        let across = thick(arms[1].max(arms[3])).max(light);
        let along = thick(arms[0].max(arms[2])).max(light);
        let (left, right) = (middle.0 - across / 2, middle.0 - across / 2 + across);
        let (top, bottom) = (middle.1 - along / 2, middle.1 - along / 2 + along);
        let line = |arm: u8, middle: i32| (middle - thick(arm) / 2, thick(arm));
        let (row, size) = line(arms[0], middle.1);
        pen.fill(Rect::new(x, row, left - x, size));
        let (row, size) = line(arms[2], middle.1);
        pen.fill(Rect::new(right, row, x + width - right, size));
        let (column, size) = line(arms[1], middle.0);
        pen.fill(Rect::new(column, y, size, top - y));
        let (column, size) = line(arms[3], middle.0);
        pen.fill(Rect::new(column, bottom, size, y + height - bottom));
        // What they have in common, once.
        pen.fill(Rect::new(left, top, right - left, bottom - top));
        return true;
    }
    if let Some(corner) = "╭╮╯╰".chars().position(|it| it == character) {
        round(&mut pen, place, corner, light);
        return true;
    }
    let eighth = |size: i32, count: i32| (size * count + 4) / 8;
    let number = character as i32;
    match character {
        '▀' => pen.fill(Rect::new(x, y, width, eighth(height, 4))),
        '▁'..='█' => {
            let size = eighth(height, number - '▀' as i32);
            pen.fill(Rect::new(x, y + height - size, width, size));
        }
        '▉'..='▏' => {
            let size = eighth(width, 8 - (number - '█' as i32));
            pen.fill(Rect::new(x, y, size.max(1), height));
        }
        '▐' => {
            let left = eighth(width, 4);
            pen.fill(Rect::new(x + left, y, width - left, height));
        }
        '░'..='▓' => {
            let part = 64 * (number - '░' as i32 + 1);
            pen.fill_with(place, fade(color, part as u8));
        }
        '▔' => pen.fill(Rect::new(x, y, width, eighth(height, 1).max(1))),
        '▕' => {
            let size = eighth(width, 1).max(1);
            pen.fill(Rect::new(x + width - size, y, size, height));
        }
        _ => {
            let Some((_, quarters)) = QUARTERS.iter().find(|(it, _)| *it == character) else {
                return false;
            };
            let (half, middle) = (eighth(width, 4), eighth(height, 4));
            let areas = [
                Rect::new(x, y, half, middle),
                Rect::new(x + half, y, width - half, middle),
                Rect::new(x, y + middle, half, height - middle),
                Rect::new(x + half, y + middle, width - half, height - middle),
            ];
            let full = areas
                .into_iter()
                .zip(quarters)
                .filter(|(_, is_full)| **is_full);
            full.for_each(|(area, _)| pen.fill(area));
        }
    }
    true
}

/// A quarter of a circle in a corner: `╭`, `╮`, `╯`, or `╰`.
fn round(pen: &mut Pen, place: Rect, corner: usize, light: i32) {
    let (goes_left, goes_up) = (matches!(corner, 1 | 2), matches!(corner, 2 | 3));
    // The middle of the lines that it connects.
    let line = f64::from(light) / 2.0;
    let x = f64::from(place.x + place.width / 2 - light / 2) + line;
    let y = f64::from(place.y + place.height / 2 - light / 2) + line;
    let radius = f64::from(place.width / 2);
    let sign = |is_back: bool| if is_back { -1.0 } else { 1.0 };
    let center = (x + sign(goes_left) * radius, y + sign(goes_up) * radius);
    let Some(area) = pen
        .clip
        .intersection(pen.picture.area())
        .and_then(|clip| clip.intersection(place))
    else {
        return;
    };
    for row in area.y..area.bottom() {
        for column in area.x..area.right() {
            let at = (f64::from(column) + 0.5, f64::from(row) + 0.5);
            // Behind the circle, straight lines go on to the edge.
            let across = (center.0 - at.0) * sign(goes_left);
            let along = (center.1 - at.1) * sign(goes_up);
            let distance = match (across > 0.0, along > 0.0) {
                (true, true) => across.hypot(along) - radius,
                (true, false) => (at.0 - x).abs().max(0.0),
                (false, true) => (at.1 - y).abs().max(0.0),
                (false, false) => continue,
            };
            let covered = (line + 0.5 - distance.abs()).clamp(0.0, 1.0);
            let at = row as usize * pen.picture.width as usize + column as usize;
            let pixel = &mut pen.picture.pixels[at];
            *pixel = over(fade(pen.color, (covered * 255.0) as u8), *pixel);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHITE: u32 = 0xffff_ffff;

    fn drawn(character: char) -> (bool, Vec<u32>) {
        let mut picture = Picture::new(9, 20);
        let area = picture.area();
        let is_drawn = draw(&mut picture, area, area, character, WHITE);
        (is_drawn, picture.pixels.to_vec())
    }

    #[test]
    fn lines_reach_the_edges_where_the_next_ones_start() {
        let edge = |character, x: usize, y: usize| drawn(character).1[y * 9 + x] > 0x8000_0000;
        for (character, arms) in [
            ('─', [true, false, true, false]),
            ('┼', [true; 4]),
            ('┏', [false, false, true, true]),
            ('╭', [false, false, true, true]),
            ('╯', [true, true, false, false]),
            ('╰', [false, true, true, false]),
            ('╮', [true, false, false, true]),
        ] {
            let found = [
                edge(character, 0, 10),
                edge(character, 4, 0),
                edge(character, 8, 10),
                edge(character, 4, 19),
            ];
            assert_eq!(found, arms, "{character}");
        }
    }

    #[test]
    fn blocks_have_their_sizes() {
        let count = |character| {
            let pixels = drawn(character).1;
            pixels.iter().filter(|pixel| **pixel == WHITE).count()
        };
        assert_eq!((count('█'), count('▀'), count('▄')), (180, 90, 90));
        assert_eq!(count('▌') + count('▐'), 180);
        assert_eq!(count('▛') + count('▗'), 180);
        assert_eq!(count('▚') + count('▞'), 180);
        assert!(drawn('▒').1.iter().all(|pixel| pixel >> 24 == 128));
        assert!(!drawn('╬').0 && !drawn('a').0);
    }
}
