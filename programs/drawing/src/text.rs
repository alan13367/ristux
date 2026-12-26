//! Text in fonts that scale: Inter for what people read, and JetBrains Mono for terminals.
//!
//! Text goes from left to right. A character that a font does not have comes from the other one, or
//! from any other font that is installed, such as those for East Asia and for emoji. If none has it,
//! there is a box.

use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
};

use memmap2::Mmap;

use swash::{
    CacheKey, FontDataRef, FontRef, GlyphId,
    scale::{Render, ScaleContext, Source, image::Content},
    shape::ShapeContext,
    text::{ClusterBreak, Codepoint},
    zeno::{Format, Vector},
};

use crate::{
    families::{families, files, own_directory},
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
    const ALL: [Self; Self::COUNT] = [
        Self::Plain,
        Self::Strong,
        Self::Mono,
        Self::MonoBold,
        Self::MonoItalic,
        Self::MonoBoldItalic,
    ];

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

/// The directories with the fonts of `Style`.
const OWN: [&str; 2] = ["inter", "jetbrains-mono"];
/// As a character after another one: it is a picture with colors.
const AS_PICTURE: char = '\u{fe0f}';

/// Where a character comes from.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Face {
    /// The user has chosen it.
    Chosen(Style),
    Own(Style),
    /// Its place in the list of all others.
    Other(usize),
}

/// Fonts of East Asia are large, and all programs share what is mapped. But only files of the system
/// never become shorter while somebody uses them.
enum Data {
    Mapped(Mmap),
    Read(Vec<u8>),
}

impl std::ops::Deref for Data {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Mapped(data) => data,
            Self::Read(data) => data,
        }
    }
}

pub(crate) struct Font {
    data: Data,
    offset: u32,
    key: CacheKey,
    /// For fonts that have all weights in one file.
    pub weight: Option<f32>,
}

impl Font {
    pub fn read(path: &Path) -> Option<Self> {
        let data = if path.starts_with(DIRECTORY) {
            let file = File::open(path).ok()?;
            // SAFETY: these belong to the system, whose files are replaced and never changed.
            Data::Mapped(unsafe { Mmap::map(&file) }.ok()?)
        } else {
            Data::Read(fs::read(path).ok()?)
        };
        // Files with several fonts have one for each language.
        let count = FontDataRef::new(&data)?.len();
        let index = language().filter(|index| *index < count).unwrap_or(0);
        let FontRef { offset, key, .. } = FontRef::from_index(&data, index)?;
        Some(Self {
            data,
            offset,
            key,
            weight: None,
        })
    }

    fn has_colors(&self) -> bool {
        self.get().color_palettes().next().is_some()
    }

    fn variations(&self) -> impl Iterator<Item = (&'static str, f32)> {
        self.weight.into_iter().map(|weight| ("wght", weight))
    }

    pub fn get(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

/// The font for the language of the user in Noto Sans CJK. The same character often looks different
/// in Japan, Korea, and China.
fn language() -> Option<usize> {
    let names = ["LC_ALL", "LC_CTYPE", "LANG"];
    let name = names.iter().find_map(|name| {
        let value = std::env::var(name).ok()?;
        (!value.is_empty()).then_some(value)
    });
    let name = name.unwrap_or_default();
    Some(match name.split(['.', '@']).next()? {
        name if name.starts_with("ja") => 0,
        name if name.starts_with("ko") => 1,
        "zh_HK" | "zh_MO" => 4,
        "zh_TW" => 3,
        // Most people who write such characters.
        _ => 2,
    })
}

/// The fonts besides our own, first those of the user.
fn others(directory: &Path) -> Vec<Font> {
    let own = own_directory().map(|path| files(&path)).unwrap_or_default();
    let of_system = files(directory).into_iter().filter(|path| {
        let name = path.strip_prefix(directory).unwrap_or(path);
        !OWN.iter().any(|own| name.starts_with(own))
    });
    let all = own.into_iter().chain(of_system);
    all.filter_map(|path| Font::read(&path)).collect()
}

/// How much of each pixel a character covers, or its colors.
#[derive(Debug, Default)]
pub(crate) struct Shape {
    pub left: i32,
    /// Above the line on which the characters stand.
    pub top: i32,
    pub width: usize,
    pub covered: Vec<u8>,
    /// Pixels like those of a picture. Then nothing is covered.
    pub colors: Vec<u32>,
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
    face: Face,
    glyph: GlyphId,
    x: f32,
    y: f32,
}

type ShapeKey = (Face, u32, GlyphId, u8);

pub struct Fonts {
    directory: PathBuf,
    /// They are read when somebody needs them.
    fonts: [Option<Option<Font>>; Style::COUNT],
    /// The families that the user wants, for text and for terminals, and their fonts.
    wanted: [Option<String>; 2],
    chosen: [Option<Font>; Style::COUNT],
    others: Option<Vec<Font>>,
    layout: ShapeContext,
    scale: ScaleContext,
    shapes: HashMap<ShapeKey, Rc<Shape>>,
    /// Where characters come from.
    places: HashMap<(Style, char, bool), (Face, GlyphId)>,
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
            wanted: [None, None],
            chosen: [const { None }; Style::COUNT],
            others: None,
            layout: ShapeContext::new(),
            scale: ScaleContext::new(),
            shapes: HashMap::new(),
            places: HashMap::new(),
        }
    }

    /// Takes other families for text and for terminals, or our own ones. Returns whether something
    /// looks different now. A family that is not there changes nothing.
    pub fn choose(&mut self, text: Option<&str>, mono: Option<&str>) -> bool {
        let wanted = [text, mono].map(|name| name.map(String::from));
        if wanted == self.wanted {
            return false;
        }
        let all = if wanted == [None, None] {
            Vec::new()
        } else {
            families(&self.directory)
        };
        let find = |is_mono: bool| {
            let name = wanted[usize::from(is_mono)].as_ref()?;
            let mut all = all.iter();
            all.find(|it| it.name == *name && (it.is_mono || !is_mono))
        };
        self.chosen = Style::ALL.map(|style| {
            let is_mono = !matches!(style, Style::Plain | Style::Strong);
            find(is_mono).and_then(|family| family.font(style))
        });
        self.wanted = wanted;
        self.shapes.clear();
        self.places.clear();
        true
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
            .get_or_insert_with(|| Font::read(&path))
            .as_ref()
    }

    pub fn metrics(&mut self, style: Style, size: f32) -> Metrics {
        self.load(style);
        let chosen = self.font(Face::Chosen(style));
        let Some(font) = chosen.or_else(|| self.font(Face::Own(style))) else {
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

    fn font(&self, face: Face) -> Option<&Font> {
        match face {
            Face::Chosen(style) => self.chosen[style as usize].as_ref(),
            Face::Own(style) => self.fonts[style as usize].as_ref()?.as_ref(),
            Face::Other(index) => self.others.as_ref()?.get(index),
        }
    }

    fn in_others(&mut self, character: char, has_colors: bool) -> Option<(Face, GlyphId)> {
        let directory = &self.directory;
        let others = self.others.get_or_insert_with(|| others(directory));
        others.iter().enumerate().find_map(|(index, font)| {
            let glyph = font.get().charmap().map(character);
            (glyph != 0 && (!has_colors || font.has_colors()))
                .then_some((Face::Other(index), glyph))
        })
    }

    /// The font that has a character, and its number there.
    fn find(&mut self, style: Style, character: char, as_picture: bool) -> Option<(Face, GlyphId)> {
        if let Some(place) = self.places.get(&(style, character, as_picture)) {
            return Some(*place);
        }
        let mut number = |style| {
            let glyph = self.load(style)?.get().charmap().map(character);
            Some((Face::Own(style), glyph))
        };
        let own = number(style);
        let chosen = self.font(Face::Chosen(style)).and_then(|font| {
            let glyph = font.get().charmap().map(character);
            (glyph != 0).then_some((Face::Chosen(style), glyph))
        });
        let known = own.filter(|(_, glyph)| *glyph != 0);
        let known = chosen.or(known);
        let known = known.or_else(|| {
            let glyph = self.load(style.other())?.get().charmap().map(character);
            (glyph != 0).then_some((Face::Own(style.other()), glyph))
        });
        let place = match known {
            Some(known) if !as_picture => known,
            _ => self.in_others(character, as_picture).or(known).or(own)?,
        };
        if self.places.len() >= MOST_SHAPES {
            self.places.clear();
        }
        self.places.insert((style, character, as_picture), place);
        Some(place)
    }

    /// Lays out one line of text.
    pub fn line(&mut self, style: Style, size: f32, text: &str) -> Line {
        let mut line = Line {
            size,
            ..Line::default()
        };
        // Parts whose characters come from the same font.
        let mut parts: Vec<(Face, Range<usize>)> = Vec::new();
        let mut characters = text.char_indices().peekable();
        while let Some((start, character)) = characters.next() {
            let as_picture = characters.next_if(|(_, next)| *next == AS_PICTURE);
            let mark = as_picture.map_or(0, |(_, mark)| mark.len_utf8());
            let end = start + character.len_utf8() + mark;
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
            let Some((found, _)) = self.find(style, character, as_picture.is_some()) else {
                continue;
            };
            match parts.last_mut().filter(|(last, _)| *last == found) {
                Some((_, range)) => range.end = end,
                None => parts.push((found, start..end)),
            }
        }
        for (face, range) in parts {
            let start = range.start;
            let text = &text[range];
            let script = text.chars().map(|it| it.script()).find(|it| it.is_real());
            // Not `self.font`, because the layout changes at the same time.
            let font = match face {
                Face::Chosen(style) => self.chosen[style as usize].as_ref(),
                Face::Own(style) => self.fonts[style as usize].as_ref().and_then(Option::as_ref),
                Face::Other(index) => self.others.as_ref().and_then(|others| others.get(index)),
            };
            let Some(font) = font else {
                continue;
            };
            let mut shaper = self.layout.builder(font.get()).size(size);
            shaper = shaper.variations(font.variations());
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
                        face,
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

    fn shape(&mut self, face: Face, size: f32, glyph: GlyphId, step: u8) -> Rc<Shape> {
        let key = (face, size.to_bits(), glyph, step);
        if let Some(shape) = self.shapes.get(&key) {
            return Rc::clone(shape);
        }
        let shape = self.draw_shape(face, size, glyph, f32::from(step) / STEPS);
        let shape = Rc::new(shape.unwrap_or_default());
        if self.shapes.len() >= MOST_SHAPES {
            self.shapes.clear();
        }
        self.shapes.insert(key, Rc::clone(&shape));
        shape
    }

    fn draw_shape(&mut self, face: Face, size: f32, glyph: GlyphId, x: f32) -> Option<Shape> {
        let font = match face {
            Face::Chosen(style) => self.chosen[style as usize].as_ref()?,
            Face::Own(style) => self.fonts[style as usize].as_ref()?.as_ref()?,
            Face::Other(index) => self.others.as_ref()?.get(index)?,
        };
        let scaler = self.scale.builder(font.get()).size(size);
        let mut scaler = scaler.variations(font.variations()).build();
        let image = Render::new(&[Source::ColorOutline(0), Source::Outline])
            .format(Format::Alpha)
            .offset(Vector::new(x, 0.0))
            .render(&mut scaler, glyph)?;
        let mut shape = Shape {
            left: image.placement.left,
            top: image.placement.top,
            width: image.placement.width as usize,
            ..Shape::default()
        };
        if image.content == Content::Color {
            shape.colors = image.data.chunks_exact(4).map(pixel).collect();
        } else {
            shape.covered = image.data;
        }
        Some(shape)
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
            let shape = self.shape(piece.face, line.size, piece.glyph, step);
            draw_shape(picture, clip, &shape, (x.floor() as i32, y), color);
        }
    }

    /// Whether our own fonts have a character, which then fits into a grid.
    pub fn is_own(&mut self, style: Style, character: char) -> bool {
        let place = self.find(style, character, false);
        matches!(place, Some((Face::Own(_) | Face::Chosen(_), glyph)) if glyph != 0)
    }

    /// Draws one character alone, for grids whose places are this wide. Returns whether a font
    /// has it.
    pub fn draw_character(
        &mut self,
        picture: &mut Picture,
        clip: Rect,
        (style, mut size): (Style, f32),
        character: char,
        (mut place, width): ((i32, i32), i32),
        color: u32,
    ) -> bool {
        let Some((face, glyph)) = self.find(style, character, false) else {
            return false;
        };
        // Our fonts for terminals fit. Others stand in the middle.
        if let Face::Other(_) = face
            && let Some(font) = self.font(face)
        {
            let own = font
                .get()
                .glyph_metrics(&[])
                .scale(size)
                .advance_width(glyph);
            let room = width as f32;
            if own > room {
                size *= room / own;
            } else {
                place.0 += ((room - own) / 2.0).round() as i32;
            }
        }
        let shape = self.shape(face, size, glyph, 0);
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

/// A pixel from its red, green, blue, and opacity.
fn pixel(bytes: &[u8]) -> u32 {
    let [red, green, blue, opacity] = *bytes else {
        return 0;
    };
    u32::from_be_bytes([opacity, red, green, blue])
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
    let height = shape.covered.len().max(shape.colors.len()) / shape.width;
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
        if let Some(colors) = shape.colors.get(from..from + width) {
            for (pixel, own) in picture.pixels[to..to + width].iter_mut().zip(colors) {
                // The opacity of the text is that of the whole picture.
                *pixel = over(fade(*own, (color >> 24) as u8), *pixel);
            }
            continue;
        }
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
        assert!(fonts.draw_character(&mut picture, place.0, place.1, 'x', ((30, 20), 9), !0));
        assert!(!fonts.draw_character(
            &mut picture,
            place.0,
            place.1,
            '\u{10fffd}',
            ((30, 20), 18),
            !0
        ));
        assert!(inked(&picture, Rect::new(30, 5, 20, 16)));
    }

    #[test]
    fn other_fonts_have_the_rest() {
        let Some(mut fonts) = fonts() else {
            return;
        };
        // Each is as wide as high.
        let line = fonts.line(Style::Plain, 20.0, "a漢字かな한글");
        let wide = line
            .pieces
            .iter()
            .filter(|it| matches!(it.face, Face::Other(_)));
        assert_eq!(wide.count(), 6);
        assert!(line.pieces.iter().all(|it| it.glyph != 0));
        // Several characters that are one picture, and one that is text without a mark.
        for (text, count) in [("👩‍👩‍👧", 1), ("🇪🇸🇯🇵", 2), ("👍🏽", 1), ("❤\u{fe0f}", 1)]
        {
            let line = fonts.line(Style::Strong, 20.0, text);
            assert_eq!(
                line.pieces.iter().filter(|it| it.glyph != 0).count(),
                count,
                "{text}"
            );
            assert!(matches!(line.pieces[0].face, Face::Other(_)), "{text}");
        }
        let heart = fonts.line(Style::Mono, 20.0, "❤").pieces[0].face;
        assert!(matches!(heart, Face::Own(_)));
        // The user can choose others, which take what they do not have from ours.
        let names = |fonts: &Fonts| families(&fonts.directory);
        let all: Vec<(String, bool)> = names(&fonts)
            .into_iter()
            .map(|it| (it.name, it.is_mono))
            .collect();
        assert!(all.contains(&("Inter".into(), false)), "{all:?}");
        assert!(all.contains(&("JetBrains Mono".into(), true)), "{all:?}");
        assert!(
            !all.iter().any(|(name, _)| name.contains("moji")),
            "{all:?}"
        );
        let width = |fonts: &mut Fonts| fonts.line(Style::Strong, 20.0, "will").width;
        let before = width(&mut fonts);
        assert!(!fonts.choose(None, None));
        assert!(fonts.choose(Some("JetBrains Mono"), Some("Inter")));
        assert!(width(&mut fonts) > before + 5.0);
        let face = fonts.line(Style::MonoBold, 20.0, "a").pieces[0].face;
        assert_eq!(face, Face::Own(Style::MonoBold));
        assert!(fonts.choose(Some("Nowhere"), None));
        assert_eq!(width(&mut fonts), before);
        let mut picture = Picture::new(40, 40);
        let area = picture.area();
        let font = (Style::Mono, 30.0);
        assert!(fonts.draw_character(&mut picture, area, font, '🔴', ((0, 30), 36), !0));
        let [_, red, green, blue] = picture.pixels[20 * 40 + 18].to_be_bytes();
        assert!(red > 180 && green < 90 && blue < 90, "{red} {green} {blue}");
    }
}
