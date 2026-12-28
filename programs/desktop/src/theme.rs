//! How the desktop looks: colors, sizes, and the pictures that it draws itself.

use std::rc::Rc;

use tiny_skia::{
    Color, FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, Rect as Area, Stroke, Transform,
};

use ristux_drawing::{logo, pictures, shapes};
use ristux_settings::{Background, Desktop as Settings, identity};

use crate::{
    paint::Picture,
    text::{Fonts, Style},
};

const TITLE_HEIGHT: i32 = 34;
/// The size of text for which these sizes are.
const USUAL_TEXT: f32 = 14.0;
/// Each of the three buttons of a window, from the right.
const BUTTON_WIDTH: i32 = 40;

const TEXT_SIZE: f32 = 14.0;
const CLOSING: u32 = 0xffd4_3d4c;

/// A color through which one can see what is below it.
pub fn see_through(color: u32) -> u32 {
    const OPACITY: u32 = 90;
    let part = |shift: u32| ((color >> shift & 0xff) * OPACITY / 255) << shift;
    OPACITY << 24 | part(16) | part(8) | part(0)
}

/// Where the shadow of a window ends. The active one is higher.
const SHADOWS: [(i32, f32); 2] = [(18, 0.28), (34, 0.46)];

/// The sizes of titles, which grow with the size of the text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sizes {
    scale: f32,
    pub title: i32,
    pub button: i32,
    /// The radius of the corners of windows.
    pub rounding: i32,
    pub has_buttons_left: bool,
}

impl Sizes {
    pub fn new(settings: &Settings) -> Self {
        let scale = settings.text_size / USUAL_TEXT;
        let pixels = |length: i32| (length as f32 * scale).round() as i32;
        Self {
            scale,
            title: pixels(TITLE_HEIGHT),
            button: pixels(BUTTON_WIDTH),
            rounding: pixels(settings.rounding),
            has_buttons_left: settings.has_buttons_left,
        }
    }

    /// The button at a place in a title of this width.
    pub fn button_at(&self, x: i32, width: i32) -> Option<Button> {
        let from_edge = if self.has_buttons_left { x } else { width - 1 - x };
        BUTTONS.get(usize::try_from(from_edge / self.button).ok()?).copied()
    }
}

/// The colors of titles.
pub struct Colors {
    active: u32,
    inactive: u32,
    /// The text, and the signs on the buttons.
    sign: u32,
    inactive_text: u32,
    hovered: u32,
    /// The thin line around windows, so that they end somewhere above others like them.
    edge: u32,
}

impl Colors {
    pub fn new(is_dark: bool) -> Self {
        match is_dark {
            true => Self {
                active: 0xff26_3134,
                inactive: 0xff1c_2527,
                sign: 0xffe4_e2dc,
                inactive_text: 0xff8d_9a9a,
                hovered: 0xff3b_494c,
                edge: 0x2424_2424,
            },
            false => Self {
                active: 0xffe6_e1d8,
                inactive: 0xfff2_efe9,
                sign: 0xff24_2f31,
                inactive_text: 0xff7b_8381,
                hovered: 0xffd3_ccc0,
                edge: 0x2800_0000,
            },
        }
    }
}

/// The shadows of windows, for those that are not active and the one that is. They reach this many
/// pixels further than the window.
pub fn shadows(settings: &Settings, sizes: Sizes, colors: &Colors) -> [(Rc<Picture>, i32); 2] {
    SHADOWS.map(|(size, opacity)| {
        // Without one, the line at the edge is still there.
        let (size, opacity) = match settings.has_shadows {
            true => (size, opacity),
            false => (2, 0.0),
        };
        let shadow = shapes::window_shadow(sizes.rounding, size, opacity, colors.edge);
        (Rc::new(shadow), size)
    })
}

/// What is behind all windows.
pub fn background(settings: &Settings, (width, height): (i32, i32)) -> Rc<Picture> {
    let (top, bottom) = match &settings.background {
        Background::Colors(top, bottom) => (*top, *bottom),
        Background::Picture(path) => match pictures::read(path) {
            Ok(picture) => {
                let mut picture = pictures::covering(&picture, width, height);
                // Whatever is transparent has black behind it.
                picture.pixels.iter_mut().for_each(|it| *it |= 0xff00_0000);
                picture.is_opaque = true;
                return Rc::new(picture);
            }
            Err(error) => {
                eprintln!("desktop: {}: {error}", path.display());
                (identity::VERDIGRIS, identity::DEEP)
            }
        },
    };
    let mut picture = match settings.has_lights {
        true => shapes::lit_gradient(width, height, top, bottom, settings.accent),
        false => shapes::gradient(width, height, top, bottom),
    };
    if settings.has_signs {
        logo::background(&mut picture);
    }
    Rc::new(picture)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Button {
    Close,
    Maximize,
    Minimize,
}

/// From the edge of the window on.
const BUTTONS: [Button; 3] = [Button::Close, Button::Maximize, Button::Minimize];

/// All that changes how a title looks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Title {
    pub text: String,
    pub width: i32,
    pub is_active: bool,
    pub is_maximized: bool,
    pub is_round: bool,
    pub hovered: Option<Button>,
}

fn paint(color: u32) -> Paint<'static> {
    let [blue, green, red, alpha] = color.to_le_bytes();
    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(red, green, blue, alpha));
    paint.anti_alias = true;
    paint
}

fn finish(pixmap: &Pixmap) -> Picture {
    let pixels = pixmap.pixels().iter().map(|pixel| {
        let colors = [pixel.blue(), pixel.green(), pixel.red(), pixel.alpha()];
        u32::from_le_bytes(colors)
    });
    Picture {
        width: pixmap.width() as i32,
        height: pixmap.height() as i32,
        pixels: pixels.collect(),
        is_opaque: false,
    }
}

fn lines(points: &[(f32, f32)], is_closed: bool) -> Option<Path> {
    let mut path = PathBuilder::new();
    let (first, rest) = points.split_first()?;
    path.move_to(first.0, first.1);
    rest.iter().for_each(|(x, y)| path.line_to(*x, *y));
    if is_closed {
        path.close();
    }
    path.finish()
}

/// What the pointer looks like.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shape {
    Arrow,
    /// Where text can be marked.
    Text,
    /// What it is on does something, such as a link.
    Hand,
    Cross,
    /// Something cannot be done here.
    Not,
    /// Something can go in all directions.
    Move,
    // The directions in which a border can go.
    LeftRight,
    UpDown,
    /// From the upper left corner to the lower right one.
    Falling,
    Rising,
}

impl Shape {
    pub const ALL: [Self; 10] = [
        Self::Arrow,
        Self::Text,
        Self::Hand,
        Self::Cross,
        Self::Not,
        Self::Move,
        Self::LeftRight,
        Self::UpDown,
        Self::Falling,
        Self::Rising,
    ];
}

/// The picture of a pointer, and its pixel that points.
pub fn pointer(shape: Shape, scale: f32) -> (Rc<Picture>, (i32, i32)) {
    const SIZE: u32 = 23;
    const MIDDLE: f32 = SIZE as f32 / 2.0;
    let large = |length: i32| (length as f32 * scale) as i32;
    let around: (&[&[(f32, f32)]], &[f32]) = match shape {
        // The point of the arrow is not quite in its corner.
        Shape::Arrow => return (arrow(scale), (large(1), large(1))),
        Shape::Hand => return (hand(scale), (large(7), large(1))),
        Shape::Text => (
            &[
                &[(0.0, -8.0), (0.0, 8.0)],
                &[(-2.5, -8.0), (2.5, -8.0)],
                &[(-2.5, 8.0), (2.5, 8.0)],
            ],
            &[0.0],
        ),
        Shape::Cross => (&[&[(-8.0, 0.0), (8.0, 0.0)]], &[0.0, 90.0]),
        Shape::Not => (&[&[(-6.0, 0.0), (6.0, 0.0)]], &[45.0]),
        Shape::Move => (DOUBLE_ARROW, &[0.0, 90.0]),
        Shape::LeftRight => (DOUBLE_ARROW, &[0.0]),
        Shape::UpDown => (DOUBLE_ARROW, &[90.0]),
        Shape::Falling => (DOUBLE_ARROW, &[45.0]),
        Shape::Rising => (DOUBLE_ARROW, &[-45.0]),
    };
    let Some(mut pixmap) = new_pixmap(SIZE, SIZE, scale) else {
        return Default::default();
    };
    // A light edge, so that it can be seen on everything.
    for (color, width) in [(0xffff_ffff, 4.0), (0xff11_1111, 1.6)] {
        let pen = Stroke {
            width,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        let (lines_of_shape, angles) = around;
        for angle in angles {
            let place = Transform::from_rotate(*angle).post_translate(MIDDLE, MIDDLE);
            let place = place.post_scale(scale, scale);
            for path in lines_of_shape.iter().filter_map(|it| lines(it, false)) {
                pixmap.stroke_path(&path, &paint(color), &pen, place, None);
            }
        }
        if shape == Shape::Not
            && let Some(circle) = PathBuilder::from_circle(MIDDLE, MIDDLE, 7.0)
        {
            let same = Transform::from_scale(scale, scale);
            pixmap.stroke_path(&circle, &paint(color), &pen, same, None);
        }
    }
    let middle = (MIDDLE * scale) as i32;
    (Rc::new(finish(&pixmap)), (middle, middle))
}

fn new_pixmap(width: u32, height: u32, scale: f32) -> Option<Pixmap> {
    let large = |length: u32| (length as f32 * scale).ceil() as u32;
    Pixmap::new(large(width), large(height))
}

const DOUBLE_ARROW: &[&[(f32, f32)]] = &[
    &[(-8.0, 0.0), (8.0, 0.0)],
    &[(-4.5, -3.5), (-8.0, 0.0), (-4.5, 3.5)],
    &[(4.5, -3.5), (8.0, 0.0), (4.5, 3.5)],
];

/// A hand with a finger that points up.
fn hand(scale: f32) -> Rc<Picture> {
    let points = &[
        (6.0, 13.0),
        (6.0, 2.8),
        (7.5, 1.4),
        (9.0, 2.8),
        (9.0, 8.8),
        (10.6, 8.2),
        (12.0, 9.2),
        (13.4, 9.0),
        (14.6, 10.2),
        (16.0, 10.2),
        (17.0, 11.6),
        (17.0, 16.0),
        (15.0, 20.4),
        (8.0, 20.4),
        (2.8, 14.2),
        (3.6, 12.6),
    ];
    outlined(points, scale)
}

/// The arrow, whose point is the pixel in the upper left corner.
fn arrow(scale: f32) -> Rc<Picture> {
    let points = &[
        (1.0, 1.0),
        (1.0, 17.0),
        (5.0, 13.3),
        (7.8, 19.6),
        (10.6, 18.4),
        (7.9, 12.2),
        (13.0, 12.0),
    ];
    outlined(points, scale)
}

/// A dark shape with a light edge.
fn outlined(points: &[(f32, f32)], scale: f32) -> Rc<Picture> {
    let Some((mut pixmap, path)) = new_pixmap(20, 22, scale).zip(lines(points, true)) else {
        return Rc::default();
    };
    let edge = Stroke {
        width: 1.6,
        ..Stroke::default()
    };
    let same = Transform::from_scale(scale, scale);
    pixmap.fill_path(&path, &paint(0xff11_1111), FillRule::Winding, same, None);
    pixmap.stroke_path(&path, &paint(0xffff_ffff), &edge, same, None);
    Rc::new(finish(&pixmap))
}

/// The bar above a window.
pub fn title(title: &Title, sizes: Sizes, colors: &Colors, fonts: &mut Fonts) -> Rc<Picture> {
    let (width, height) = (title.width as f32, sizes.title as f32);
    let button_width = sizes.button as f32;
    let Some(mut pixmap) = Pixmap::new(title.width.max(1) as u32, sizes.title as u32) else {
        return Rc::default();
    };
    let same = Transform::identity();
    let color = if title.is_active {
        colors.active
    } else {
        colors.inactive
    };
    // The curve of a quarter of a circle.
    let round = match title.is_round {
        true => (sizes.rounding as f32).min(width / 2.0),
        false => 0.0,
    };
    let bend = round * 0.4477;
    let mut path = PathBuilder::new();
    path.move_to(0.0, height);
    path.line_to(0.0, round);
    path.cubic_to(0.0, bend, bend, 0.0, round, 0.0);
    path.line_to(width - round, 0.0);
    path.cubic_to(width - bend, 0.0, width, bend, width, round);
    path.line_to(width, height);
    path.close();
    let Some(shape) = path.finish() else {
        return Rc::default();
    };
    pixmap.fill_path(&shape, &paint(color), FillRule::Winding, same, None);
    let mut mask = tiny_skia::Mask::new(pixmap.width(), pixmap.height());
    if let Some(mask) = &mut mask {
        mask.fill_path(&shape, FillRule::Winding, true, same);
    }
    for (index, button) in BUTTONS.into_iter().enumerate() {
        let from_edge = index as f32 * button_width;
        let left = match sizes.has_buttons_left {
            true => from_edge,
            false => width - from_edge - button_width,
        };
        if left < 0.0 || left + button_width > width {
            break;
        }
        if title.hovered == Some(button)
            && let Some(area) = Area::from_xywh(left, 0.0, button_width, height)
        {
            let color = if button == Button::Close {
                CLOSING
            } else {
                colors.hovered
            };
            pixmap.fill_rect(area, &paint(color), same, mask.as_ref());
        }
        let (x, y) = (left + button_width / 2.0, height / 2.0);
        let signs: &[(&[(f32, f32)], bool)] = match button {
            Button::Close => &[
                (&[(-4.5, -4.5), (4.5, 4.5)], false),
                (&[(4.5, -4.5), (-4.5, 4.5)], false),
            ],
            Button::Maximize if title.is_maximized => &[
                (&[(-4.5, -2.5), (2.5, -2.5), (2.5, 4.5), (-4.5, 4.5)], true),
                (&[(-1.5, -5.0), (5.0, -5.0), (5.0, 1.5)], false),
            ],
            Button::Maximize => &[(&[(-4.5, -4.5), (4.5, -4.5), (4.5, 4.5), (-4.5, 4.5)], true)],
            Button::Minimize => &[(&[(-5.0, 0.0), (5.0, 0.0)], false)],
        };
        let pen = Stroke {
            width: 1.4,
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        for (points, is_closed) in signs {
            if let Some(path) = lines(points, *is_closed) {
                let scale = sizes.scale;
                let place = Transform::from_row(scale, 0.0, 0.0, scale, x, y);
                pixmap.stroke_path(&path, &paint(colors.sign), &pen, place, None);
            }
        }
    }
    let mut picture = finish(&pixmap);
    draw_text(&mut picture, title, sizes, colors, fonts);
    Rc::new(picture)
}

/// The text is in the middle of the title, or as close to it as the buttons leave room for.
fn draw_text(
    picture: &mut Picture,
    title: &Title,
    sizes: Sizes,
    colors: &Colors,
    fonts: &mut Fonts,
) {
    let (edge, text_size) = (12.0 * sizes.scale, TEXT_SIZE * sizes.scale);
    let buttons = (BUTTONS.len() as i32 * sizes.button) as f32;
    let room = title.width as f32 - buttons - 2.0 * edge;
    if room < text_size || title.text.is_empty() {
        return;
    }
    let (style, color) = match title.is_active {
        true => (Style::Strong, colors.sign),
        false => (Style::Plain, colors.inactive_text),
    };
    let line = fonts.fitting_line(style, text_size, &title.text, room);
    let middle = (title.width as f32 - line.width) / 2.0;
    let start = match sizes.has_buttons_left {
        true => edge + buttons,
        false => edge,
    };
    let left = middle.min(start + room - line.width).max(start);
    let metrics = fonts.metrics(style, text_size);
    let base = (sizes.title as f32 + metrics.above - metrics.below) / 2.0;
    let area = picture.area();
    fonts.draw(picture, area, &line, (left.round(), base.round()), color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_have_round_corners_and_buttons() {
        let colors = Colors::new(true);
        let mut fonts = Fonts::from_directory("/nowhere");
        let mut look = Title {
            text: String::from("A window"),
            width: 300,
            is_active: true,
            is_maximized: false,
            is_round: true,
            hovered: None,
        };
        let mut settings = Settings::default();
        let sizes = Sizes::new(&settings);
        let plain = title(&look, sizes, &colors, &mut fonts);
        let at = |picture: &Picture, x: usize, y: usize| picture.pixels[y * 300 + x];
        assert_eq!((at(&plain, 0, 0), at(&plain, 299, 0)), (0, 0));
        assert_eq!(
            (at(&plain, 0, 33), at(&plain, 150, 0)),
            (colors.active, colors.active)
        );
        // A line through the middle of the button on the left.
        assert_ne!(at(&plain, 300 - 100, 17), colors.active);
        look.hovered = Some(Button::Close);
        look.is_maximized = true;
        look.is_round = false;
        let hovered = title(&look, sizes, &colors, &mut fonts);
        assert_eq!(
            (at(&hovered, 299, 0), at(&hovered, 0, 0)),
            (CLOSING, colors.active)
        );
        assert_eq!(sizes.button_at(299, 300), Some(Button::Close));
        assert_eq!(sizes.button_at(299 - 3 * 40, 300), None);
        settings.has_buttons_left = true;
        let sizes = Sizes::new(&settings);
        assert_eq!(sizes.button_at(45, 300), Some(Button::Maximize));
        let left = title(&look, sizes, &colors, &mut fonts);
        assert_eq!((at(&left, 0, 0), at(&left, 299, 0)), (CLOSING, colors.active));
        look.width = 1;
        assert_eq!(title(&look, sizes, &colors, &mut fonts).width, 1);
    }

    #[test]
    fn the_arrow_points_to_its_corner() {
        let arrow = arrow(1.0);
        assert_eq!((arrow.width, arrow.height), (20, 22));
        assert!(arrow.pixels[21] >> 24 > 200 && arrow.pixels[19] == 0);
    }

    #[test]
    fn all_pointers_can_be_seen_where_they_point() {
        for (shape, scale) in Shape::ALL.into_iter().flat_map(|it| [(it, 1.0), (it, 2.5)]) {
            let (picture, (x, y)) = pointer(shape, scale);
            let at = |x: i32, y: i32| picture.pixels[(y * picture.width + x) as usize] >> 24;
            assert!(at(x, y) > 200, "{shape:?} {scale}");
            assert_eq!(at(picture.width - 1, 0), 0, "{shape:?} {scale}");
        }
    }
}
