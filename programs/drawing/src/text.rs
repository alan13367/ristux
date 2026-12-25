//! Text in fonts that scale: Inter for what people read, and JetBrains Mono for terminals.
//!
//! Text goes from left to right. A character that a font does not have comes from the other one,
//! and if that has none either, there is a box.

use std::{collections::HashMap, fs, io, ops::Range, path::PathBuf, rc::Rc};

use swash::{
    CacheKey, FontRef, GlyphId,
    scale::{Render, ScaleContext, Source},
    shape::ShapeContext,
    text::{ClusterBreak, Codepoint},
    zeno::{Format, Vector},
};

use crate::{
    geometry::Rect,
    paint::{Picture, over},
};

/// Where the image has them; see `scripts/fetch_fonts.sh`.
const DIRECTORY: &str = "/usr/share/fonts";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Style {
    Plain,
    Strong,
    Mono,
    MonoBold,
    MonoItalic,
    MonoBoldItalic,
}

impl Style {
    const COUNT: usize = 6;

    fn file(self) -> &'static str {
        match self {
            Self::Plain => "inter/Inter-Regular.ttf",
            Self::Strong => "inter/Inter-SemiBold.ttf",
            Self::Mono => "jetbrains-mono/JetBrainsMono-Regular.ttf",
            Self::MonoBold => "jetbrains-mono/JetBrainsMono-Bold.ttf",
            Self::MonoItalic => "jetbrains-mono/JetBrainsMono-Italic.ttf",
            Self::MonoBoldItalic => "jetbrains-mono/JetBrainsMono-BoldItalic.ttf",
        }
    }

    /// Where characters come from that this one does not have.
    fn other(self) -> Self {
        match self {
            Self::Plain | Self::Strong => Self::Mono,
            Self::MonoBold | Self::MonoBoldItalic => Self::Strong,
            Self::Mono | Self::MonoItalic => Self::Plain,
        }
    }
}

struct Font {
    data: Vec<u8>,
    key: CacheKey,
}

impl Font {
    fn new(data: Vec<u8>) -> Option<Self> {
        let key = FontRef::from_index(&data, 0)?.key;
        Some(Self { data, key })
    }

    fn get(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: 0,
            key: self.key,
        }
    }
}

/// How much of each pixel a character covers.
#[derive(Debug, Default)]
pub(crate) struct Shape {
    pub left: i32,
    /// Above the line on which the characters stand.
    pub top: i32,
    pub width: usize,
    pub covered: Vec<u8>,
}

/// The size of a font in pixels, from the line on which the characters stand.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metrics {
    pub above: f32,
    pub below: f32,
    /// Between two lines.
    pub gap: f32,
    /// Of a zero. In a font for terminals, all are as wide.
    pub width: f32,
}

/// Text that knows where its characters go.
#[derive(Clone, Debug, Default)]
pub struct Line {
    pieces: Vec<Piece>,
    stops: Vec<(usize, f32)>,
    size: f32,
    pub width: f32,
}

#[derive(Clone, Copy, Debug)]
struct Piece {
    style: Style,
    glyph: GlyphId,
    x: f32,
    y: f32,
}

type ShapeKey = (Style, u32, GlyphId, u8);

pub struct Fonts {
    directory: PathBuf,
    /// They are read when somebody needs them.
    fonts: [Option<Option<Font>>; Style::COUNT],
    layout: ShapeContext,
    scale: ScaleContext,
    shapes: HashMap<ShapeKey, Rc<Shape>>,
    /// Where characters come from.
    places: HashMap<(Style, char), (Style, GlyphId)>,
}

/// Then all shapes are made again.
const MOST_SHAPES: usize = 4096;
/// Characters stand at a quarter of a pixel.
const STEPS: f32 = 4.0;

impl Default for Fonts {
    fn default() -> Self {
        Self::from_directory(DIRECTORY)
    }
}

impl Fonts {
    pub fn from_directory(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            fonts: [const { None }; Style::COUNT],
            layout: ShapeContext::new(),
            scale: ScaleContext::new(),
            shapes: HashMap::new(),
            places: HashMap::new(),
        }
    }

    /// Says what is wrong if a font is missing. Everything else goes on without its characters.
    pub fn check(&mut self, style: Style) -> io::Result<()> {
        if self.load(style).is_some() {
            return Ok(());
        }
        let path = self.directory.join(style.file());
        fs::read(&path)?;
        let error = format!("{} is not a font", path.display());
        Err(io::Error::new(io::ErrorKind::InvalidData, error))
    }

    fn load(&mut self, style: Style) -> Option<&Font> {
        let path = self.directory.join(style.file());
        self.fonts[style as usize]
            .get_or_insert_with(|| Font::new(fs::read(path).ok()?))
            .as_ref()
    }

    pub fn metrics(&mut self, style: Style, size: f32) -> Metrics {
        let Some(font) = self.load(style) else {
            return Metrics::default();
        };
        let font = font.get();
        let metrics = font.metrics(&[]).scale(size);
        let widths = font.glyph_metrics(&[]).scale(size);
        Metrics {
            above: metrics.ascent,
            below: metrics.descent,
            gap: metrics.leading,
            width: widths.advance_width(font.charmap().map('0')),
        }
    }

    /// The font that has a character, and its number there.
    fn find(&mut self, style: Style, character: char) -> Option<(Style, GlyphId)> {
        if let Some(place) = self.places.get(&(style, character)) {
            return Some(*place);
        }
        let mut number = |style| {
            let font = self.load(style)?;
            Some(font.get().charmap().map(character))
        };
        let own = number(style);
        let place = match own {
            Some(0) | None => match number(style.other()) {
                Some(0) | None => own.map(|glyph| (style, glyph)),
                Some(glyph) => Some((style.other(), glyph)),
            },
            Some(glyph) => Some((style, glyph)),
        }?;
        if self.places.len() >= MOST_SHAPES {
            self.places.clear();
        }
        self.places.insert((style, character), place);
        Some(place)
    }

    /// Lays out one line of text.
    pub fn line(&mut self, style: Style, size: f32, text: &str) -> Line {
        let mut line = Line {
            size,
            ..Line::default()
        };
        // Parts whose characters come from the same font.
        let mut parts: Vec<(Style, Range<usize>)> = Vec::new();
        for (start, character) in text.char_indices() {
            let end = start + character.len_utf8();
            let last = parts.last_mut();
            // What changes the character before has to stay with it.
            let joins = character.is_whitespace()
                || matches!(
                    character.cluster_break(),
                    ClusterBreak::EX | ClusterBreak::SM | ClusterBreak::ZWJ
                );
            if joins && let Some((_, range)) = last {
                range.end = end;
                continue;
            }
            let Some((found, _)) = self.find(style, character) else {
                continue;
            };
            match parts.last_mut().filter(|(last, _)| *last == found) {
                Some((_, range)) => range.end = end,
                None => parts.push((found, start..end)),
            }
        }
        for (style, range) in parts {
            let start = range.start;
            let text = &text[range];
            let script = text.chars().map(|it| it.script()).find(|it| it.is_real());
            let Some(Some(font)) = &self.fonts[style as usize] else {
                continue;
            };
            let mut shaper = self.layout.builder(font.get()).size(size);
            if let Some(script) = script {
                shaper = shaper.script(script);
            }
            let mut shaper = shaper.build();
            shaper.add_str(text);
            shaper.shape_with(|cluster| {
                let source = cluster.source.start as usize;
                line.stops.push((start + source, line.width));
                for glyph in cluster.glyphs {
                    line.pieces.push(Piece {
                        style,
                        glyph: glyph.id,
                        x: line.width + glyph.x,
                        y: glyph.y,
                    });
                    line.width += glyph.advance;
                }
            });
        }
        line
    }

    /// Lays out as much of a text as there is room for, with dots at the end if it is not all.
    pub fn fitting_line(&mut self, style: Style, size: f32, text: &str, width: f32) -> Line {
        let whole = self.line(style, size, text);
        if whole.width <= width {
            return whole;
        }
        let places: Vec<usize> = text.char_indices().map(|(place, _)| place).collect();
        let shorten = |fonts: &mut Self, count: usize| {
            let text = text[..places[count]].trim_end();
            fonts.line(style, size, &format!("{text}…"))
        };
        // The largest number of characters that fits.
        let (mut low, mut high) = (0, places.len());
        while low < high {
            let middle = (low + high) / 2;
            if shorten(self, middle).width <= width {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        match low.checked_sub(1) {
            Some(count) => shorten(self, count),
            None => Line::default(),
        }
    }

    fn shape(&mut self, style: Style, size: f32, glyph: GlyphId, step: u8) -> Rc<Shape> {
        let key = (style, size.to_bits(), glyph, step);
        if let Some(shape) = self.shapes.get(&key) {
            return Rc::clone(shape);
        }
        let shape = self.draw_shape(style, size, glyph, f32::from(step) / STEPS);
        let shape = Rc::new(shape.unwrap_or_default());
        if self.shapes.len() >= MOST_SHAPES {
            self.shapes.clear();
        }
        self.shapes.insert(key, Rc::clone(&shape));
        shape
    }

    fn draw_shape(&mut self, style: Style, size: f32, glyph: GlyphId, x: f32) -> Option<Shape> {
        self.load(style)?;
        let font = self.fonts[style as usize].as_ref()?.as_ref()?;
        let mut scaler = self.scale.builder(font.get()).size(size).build();
        let image = Render::new(&[Source::Outline])
            .format(Format::Alpha)
            .offset(Vector::new(x, 0.0))
            .render(&mut scaler, glyph)?;
        Some(Shape {
            left: image.placement.left,
            top: image.placement.top,
            width: image.placement.width as usize,
            covered: image.data,
        })
    }

    /// Draws a line whose characters stand at this height. Nothing outside of `clip` changes.
    pub fn draw(
        &mut self,
        picture: &mut Picture,
        clip: Rect,
        line: &Line,
        (x, y): (f32, f32),
        color: u32,
    ) {
        for piece in &line.pieces {
            let (x, y) = (x + piece.x, (y - piece.y).round() as i32);
            let step = ((x - x.floor()) * STEPS) as u8;
            let shape = self.shape(piece.style, line.size, piece.glyph, step);
            draw_shape(picture, clip, &shape, (x.floor() as i32, y), color);
        }
    }

    /// Draws one character alone, for grids. Returns whether a font has it.
    pub fn draw_character(
        &mut self,
        picture: &mut Picture,
        clip: Rect,
        (style, size): (Style, f32),
        character: char,
        place: (i32, i32),
        color: u32,
    ) -> bool {
        let Some((style, glyph)) = self.find(style, character) else {
            return false;
        };
        let shape = self.shape(style, size, glyph, 0);
        draw_shape(picture, clip, &shape, place, color);
        glyph != 0
    }
}

impl Line {
    /// Where each cluster of characters starts, for a cursor: its place in the text and in pixels.
    /// The end of the text is not among them.
    pub fn stops(&self) -> &[(usize, f32)] {
        &self.stops
    }
}

/// A color with only a part of its opacity.
pub fn fade(color: u32, part: u8) -> u32 {
    let part = u32::from(part);
    let scale = |shift: u32| {
        let product = (color >> shift & 0xff) * part + 128;
        ((product + (product >> 8)) >> 8) << shift
    };
    scale(0) | scale(8) | scale(16) | scale(24)
}

pub(crate) fn draw_shape(
    picture: &mut Picture,
    clip: Rect,
    shape: &Shape,
    (x, y): (i32, i32),
    color: u32,
) {
    if shape.width == 0 {
        return;
    }
    let height = shape.covered.len() / shape.width;
    let area = Rect::new(
        x.saturating_add(shape.left),
        y.saturating_sub(shape.top),
        shape.width as i32,
        height as i32,
    );
    let clip = clip.intersection(picture.area());
    let Some(part) = clip.and_then(|clip| clip.intersection(area)) else {
        return;
    };
    for row in part.y..part.bottom() {
        let from = (row - area.y) as usize * shape.width + (part.x - area.x) as usize;
        let to = row as usize * picture.width as usize + part.x as usize;
        let width = part.width as usize;
        let covered = &shape.covered[from..from + width];
        for (pixel, covered) in picture.pixels[to..to + width].iter_mut().zip(covered) {
            match covered {
                0 => {}
                255 => *pixel = over(color, *pixel),
                part => *pixel = over(fade(color, *part), *pixel),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They need `FONTS=DIRECTORY`, with what `scripts/fetch_fonts.sh` has fetched.
    fn fonts() -> Option<Fonts> {
        std::env::var_os("FONTS").map(Fonts::from_directory)
    }

    #[test]
    fn colors_fade() {
        assert_eq!(fade(0xffff_8000, 255), 0xffff_8000);
        assert_eq!(fade(0xffff_8000, 0), 0);
        assert_eq!(fade(0xffff_8000, 128), 0x8080_4000);
    }

    #[test]
    fn nothing_breaks_without_fonts() {
        let mut fonts = Fonts::from_directory("/nowhere");
        assert!(fonts.check(Style::Plain).is_err());
        let line = fonts.line(Style::Plain, 13.0, "text");
        assert_eq!((line.width, line.pieces.len()), (0.0, 0));
        let mut picture = Picture::new(10, 10);
        let area = picture.area();
        fonts.draw(&mut picture, area, &line, (0.0, 8.0), !0);
        assert!(picture.pixels.iter().all(|pixel| *pixel == 0));
        assert_eq!(
            fonts.fitting_line(Style::Plain, 13.0, "text", 1.0).width,
            0.0
        );
    }

    #[test]
    fn text_is_laid_out() {
        let Some(mut fonts) = fonts() else {
            return;
        };
        for style in [Style::Strong, Style::MonoBold, Style::MonoItalic] {
            fonts.check(style).unwrap();
        }
        let width = |fonts: &mut Fonts, text| fonts.line(Style::Plain, 20.0, text).width;
        // These two move closer to each other.
        let apart = width(&mut fonts, "A") + width(&mut fonts, "V");
        assert!(width(&mut fonts, "AV") < apart - 0.5);
        assert!((width(&mut fonts, "e\u{301}") - width(&mut fonts, "é")).abs() < 0.1);
        assert!(width(&mut fonts, "Wide") > width(&mut fonts, "ill") * 1.5);
        let stops = fonts.line(Style::Plain, 20.0, "añ→b");
        let places: Vec<usize> = stops.stops().iter().map(|it| it.0).collect();
        assert_eq!(places, [0, 1, 3, 6]);
        assert!(stops.stops().is_sorted_by(|a, b| a.1 < b.1));
        let short = fonts.fitting_line(Style::Plain, 20.0, "A long title of a window", 100.0);
        assert!((70.0..=100.0).contains(&short.width), "{}", short.width);
        let metrics = fonts.metrics(Style::Mono, 15.0);
        assert!((8.9..9.1).contains(&metrics.width), "{metrics:?}");
        assert!(metrics.above > 12.0 && metrics.below > 3.0, "{metrics:?}");
    }

    #[test]
    fn text_is_drawn_where_it_belongs() {
        let Some(mut fonts) = fonts() else {
            return;
        };
        let line = fonts.line(Style::Plain, 20.0, "Hi");
        let mut picture = Picture::new(60, 40);
        let clip = Rect::new(0, 0, 14, 40);
        fonts.draw(&mut picture, clip, &line, (5.0, 30.0), 0xffff_ffff);
        let inked = |picture: &Picture, area: Rect| {
            (0..60 * 40)
                .filter(|at| area.contains(crate::geometry::Point::new(at % 60, at / 60)))
                .any(|at| picture.pixels[at as usize] != 0)
        };
        assert!(inked(&picture, Rect::new(5, 15, 9, 15)));
        assert!(!inked(&picture, Rect::new(14, 0, 46, 40)));
        assert!(!inked(&picture, Rect::new(0, 31, 60, 9)));
        let place = (picture.area(), (Style::Mono, 15.0));
        assert!(fonts.draw_character(&mut picture, place.0, place.1, 'x', (30, 20), !0));
        assert!(!fonts.draw_character(&mut picture, place.0, place.1, '日', (30, 20), !0));
        assert!(inked(&picture, Rect::new(30, 5, 20, 16)));
    }
}
