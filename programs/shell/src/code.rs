//! Links as squares that a phone can read, because there is no browser here.

use qrcodegen::{QrCode, QrCodeEcc};
use ristux_toolkit::drawing::paint::Picture;

/// What has to stay empty around the squares, or some phones do not find them.
const MARGIN: i32 = 4;
const DARK: u32 = 0xff00_0000;
const LIGHT: u32 = 0xffff_ffff;

pub struct Code(QrCode);

impl Code {
    /// `None` when the text is too long.
    pub fn new(text: &str) -> Option<Self> {
        let encode = |level| QrCode::encode_text(text, level).ok();
        let code = encode(QrCodeEcc::Medium).or_else(|| encode(QrCodeEcc::Low))?;
        Some(Self(code))
    }

    /// How many squares it has on each side, with the margin.
    fn size(&self) -> i32 {
        self.0.size() + 2 * MARGIN
    }

    fn is_dark(&self, x: i32, y: i32) -> bool {
        self.0.get_module(x - MARGIN, y - MARGIN)
    }

    /// At most as large as asked for, unless that is too small for all squares.
    pub fn picture(&self, largest: i32) -> Picture {
        let scale = (largest / self.size()).max(1);
        let side = self.size() * scale;
        let places = (0..side).flat_map(|y| (0..side).map(move |x| (x / scale, y / scale)));
        let color = |(x, y)| if self.is_dark(x, y) { DARK } else { LIGHT };
        Picture {
            width: side,
            height: side,
            pixels: places.map(color).collect(),
            is_opaque: true,
        }
    }

    /// For terminals. Each character has two squares, one above the other, and colors of its own,
    /// because many phones do not read light squares on a dark ground.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for y in (0..self.size()).step_by(2) {
            out.push_str("\x1b[38;2;0;0;0;48;2;255;255;255m");
            for x in 0..self.size() {
                out.push(match (self.is_dark(x, y), self.is_dark(x, y + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    (false, false) => ' ',
                });
            }
            out.push_str("\x1b[m\n");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_and_text_show_the_same_squares() {
        let code = Code::new("https://example.org/device").unwrap();
        let size = code.size();
        let picture = code.picture(size * 3 + 2);
        assert_eq!((picture.width, picture.height), (size * 3, size * 3));
        let text = code.text().replace("\x1b[38;2;0;0;0;48;2;255;255;255m", "");
        let lines: Vec<Vec<char>> = text
            .lines()
            .map(|line| line.trim_end_matches("\x1b[m").chars().collect())
            .collect();
        for (y, x) in (0..size).flat_map(|y| (0..size).map(move |x| (y, x))) {
            let sign = lines[y as usize / 2][x as usize];
            let is_dark = sign == '█' || sign == if y % 2 == 0 { '▀' } else { '▄' };
            let at = (y * 3 + 1) * picture.width + x * 3 + 1;
            assert_eq!(picture.pixels[at as usize] == DARK, is_dark, "{x} {y}");
            let is_margin = [x, y]
                .iter()
                .any(|it| !(MARGIN..size - MARGIN).contains(it));
            assert!(!(is_margin && is_dark));
        }
        // The corner of the first of the three large squares.
        assert!(code.is_dark(MARGIN, MARGIN) && !code.is_dark(MARGIN + 1, MARGIN + 1));
    }

    #[test]
    fn long_text_has_no_code() {
        assert!(Code::new(&"é".repeat(1400)).is_some());
        assert!(Code::new(&"é".repeat(1500)).is_none());
        assert_eq!(Code::new("a").unwrap().picture(3).width, 29);
    }
}
