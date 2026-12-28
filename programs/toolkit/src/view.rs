//! Finds a place for every element, and makes two lists of them: what to draw, and where the user
//! can do something.

use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    path::PathBuf,
    rc::Rc,
};

use ristux_drawing::{
    geometry::{Point, Rect, Region},
    paint::{Picture, over},
    pictures,
    shapes::{self, Icons},
    text::{Fonts, Line, Style, fade},
};

use ristux_highlight::Kind as Code;
use ristux_settings::Desktop;
use ristux_window::Description;

use crate::{
    document::{Document, Place, width_from},
    element::{Align, Change, Element, Kind, Length, Press},
    fields::Cursor,
    theme::{Paint, Theme},
};

/// An element, as long as it stays at its place in the tree or keeps its name.
pub(crate) type Id = u64;

/// Places and sizes in elements are for text of this size, and grow with it.
const USUAL_TEXT: f32 = 14.0;
const SHADOW: i32 = 18;
/// How much of the opacity is left of what cannot be used.
const OFF: u8 = 110;

#[derive(Clone)]
enum Shape {
    Fill(i32, u32),
    Frame(i32, i32, u32),
    Shadow(i32, i32, u32),
    /// With the height on which the characters stand.
    Text(Rc<Line>, (f32, f32), u32),
    Icon(&'static str, i32, u32),
    Picture(Rc<Picture>),
}

impl PartialEq for Shape {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Fill(a, b), Self::Fill(c, d)) => (a, b) == (c, d),
            (Self::Frame(a, b, c), Self::Frame(d, e, f))
            | (Self::Shadow(a, b, c), Self::Shadow(d, e, f)) => (a, b, c) == (d, e, f),
            (Self::Text(a, b, c), Self::Text(d, e, f)) => Rc::ptr_eq(a, d) && (b, c) == (e, f),
            (Self::Icon(a, b, c), Self::Icon(d, e, f)) => (a, b, c) == (d, e, f),
            (Self::Picture(a), Self::Picture(b)) => Rc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// Something to draw.
#[derive(Clone, PartialEq)]
struct Item {
    /// Nothing outside of it changes.
    clip: Rect,
    area: Rect,
    shape: Shape,
}

pub(crate) enum Act<M> {
    Button,
    Field {
        value: String,
        change: Change<String, M>,
        submit: Option<M>,
        is_secret: bool,
        line: Rc<Line>,
        /// Where the text starts.
        start: i32,
    },
    Editor {
        document: Rc<RefCell<Document>>,
        changed: M,
        /// Where the text starts, and the size of a character.
        start: Point,
        cell: (f32, i32),
    },
    Slider(f32, Change<f32, M>),
    Scroll {
        /// How far it can go.
        most: i32,
    },
    /// The bar beside something that scrolls, with the height of its handle.
    Bar {
        scroll: Id,
        most: i32,
        handle: i32,
    },
}

/// A place where the user can do something.
pub(crate) struct Zone<M> {
    pub id: Id,
    pub area: Rect,
    pub clip: Rect,
    /// What moves when this has to be seen.
    pub scroll: Option<Id>,
    pub act: Act<M>,
    pub click: Option<M>,
    pub second_click: Option<Change<(i32, i32), M>>,
    pub press: Option<Press<M>>,
    pub wheel: Option<Change<i32, M>>,
    pub release: Option<M>,
    pub pull: Option<M>,
    pub files: Option<Change<(Vec<PathBuf>, bool), M>>,
}

impl<M> Zone<M> {
    pub fn takes_focus(&self) -> bool {
        match self.act {
            Act::Button => self.click.is_some(),
            Act::Field { .. } | Act::Editor { .. } | Act::Slider(..) => true,
            Act::Scroll { .. } | Act::Bar { .. } => false,
        }
    }
}

/// What the user is doing. It changes how elements look.
#[derive(Default)]
pub(crate) struct Doing {
    pub hovered: Option<Id>,
    pub pressed: Option<Id>,
    /// What would take the files that the user pulls.
    pub taker: Option<Id>,
    pub focus: Option<Id>,
    /// The user goes from one element to the next with the keyboard, and has to see which it is.
    pub is_marked: bool,
    pub cursor: Cursor,
    /// It was at the end of the field, and stays there when the program writes something else.
    pub is_at_end: bool,
    /// How far each has scrolled.
    pub offsets: HashMap<Id, i32>,
    /// The row of a list that was last shown because it is chosen.
    revealed: HashMap<Id, usize>,
    /// How far the text of the field is moved, so that its cursor can be seen.
    shift: i32,
    /// The element that wanted the focus last, so that it gets it only once.
    wanted: Option<Id>,
}

type Lines = Rc<Vec<Rc<Line>>>;

/// Text that was laid out. What is not used for two pictures is forgotten.
#[derive(Default)]
struct Texts {
    hasher: RandomState,
    now: HashMap<u64, Lines>,
    before: HashMap<u64, Lines>,
}

impl Texts {
    fn get(
        &mut self,
        fonts: &mut Fonts,
        (style, size): (Style, f32),
        text: &str,
        width: i32,
        wraps: bool,
    ) -> Lines {
        let what = (style as usize, size.to_bits(), text, width, wraps);
        let key = self.hasher.hash_one(what);
        if let Some(lines) = self.now.get(&key) {
            return Rc::clone(lines);
        }
        let lines = self.before.remove(&key).unwrap_or_else(|| {
            let mut lines = Vec::new();
            if wraps {
                for part in text.split('\n') {
                    wrap(fonts, (style, size), part, width as f32, &mut lines);
                }
            } else {
                let width = width as f32 + 0.99;
                lines.push(Rc::new(fonts.fitting_line(style, size, text, width)));
            }
            Rc::new(lines)
        });
        self.now.insert(key, Rc::clone(&lines));
        lines
    }
}

/// Breaks a paragraph between words, and words that are too long anywhere.
fn wrap(
    fonts: &mut Fonts,
    (style, size): (Style, f32),
    text: &str,
    width: f32,
    lines: &mut Vec<Rc<Line>>,
) {
    let mut rest = text;
    loop {
        let line = fonts.line(style, size, rest);
        if line.width <= width {
            lines.push(Rc::new(line));
            return;
        }
        let stops = line.stops();
        let fitting = stops.iter().take_while(|(_, x)| *x <= width);
        let end = fitting.last().map_or(0, |(place, _)| *place);
        let after_space = rest[..end].rfind(' ').map(|place| place + 1);
        let first = rest.chars().next().map_or(0, char::len_utf8);
        let end = after_space.unwrap_or(end).max(first);
        let line = fonts.line(style, size, rest[..end].trim_end());
        lines.push(Rc::new(line));
        rest = &rest[end..];
        if rest.is_empty() {
            return;
        }
    }
}

/// Icons with colors in the sizes that they are shown in.
#[derive(Default)]
struct Scaled(HashMap<(*const Picture, i32), [Rc<Picture>; 2]>);

impl Scaled {
    /// The original is kept as well, so that its address stays its own.
    fn get(&mut self, picture: &Rc<Picture>, size: i32) -> Rc<Picture> {
        let make = || {
            let longest = picture.width.max(picture.height).max(1);
            let side = |side: i32| (side * size / longest).max(1);
            let new = pictures::scaled(picture, side(picture.width), side(picture.height));
            [Rc::clone(picture), Rc::new(new)]
        };
        let [_, scaled] = self
            .0
            .entry((Rc::as_ptr(picture), size))
            .or_insert_with(make);
        Rc::clone(scaled)
    }
}

/// Something that an element says to those who do not see it.
struct Said {
    area: Rect,
    clip: Rect,
    kind: &'static str,
    text: String,
    more: String,
}

/// Draws a tree of elements, and remembers what it has drawn.
pub(crate) struct Drawer {
    pub theme: Theme,
    fonts: Fonts,
    icons: Icons,
    scaled: Scaled,
    texts: Texts,
    items: Vec<Item>,
    /// The size of the last picture, and whether something was below all elements.
    last: Option<(i32, i32)>,
    /// While somebody wants to know what the elements say.
    said: Option<Vec<Said>>,
}

impl Drawer {
    pub fn new(theme: Theme, fonts: Fonts) -> Self {
        Self {
            theme,
            fonts,
            icons: Icons::default(),
            scaled: Scaled::default(),
            texts: Texts::default(),
            items: Vec::new(),
            last: None,
            said: None,
        }
    }

    pub fn choose_fonts(&mut self, desktop: &Desktop) {
        let (text, mono) = (desktop.font.as_deref(), desktop.terminal_font.as_deref());
        if self.fonts.choose(text, mono) {
            self.texts = Texts::default();
            self.last = None;
        }
    }

    /// Draws what looks different now, and returns where that is.
    pub fn draw<M: Clone>(
        &mut self,
        picture: &mut Picture,
        root: &Element<M>,
        doing: &mut Doing,
        below: Option<Paint>,
    ) -> (Vec<Rect>, Vec<Zone<M>>) {
        let whole = picture.area();
        let (items, zones) = self.make(whole, root, doing, below);
        self.texts.before = std::mem::take(&mut self.texts.now);

        let mut damage = Region::default();
        let size = (picture.width, picture.height);
        if self.last.replace(size) == Some(size) {
            compare(&self.items, &items, &mut damage);
        } else {
            damage.add(whole);
        }
        self.items = items;
        damage.clip(whole);
        for part in damage.rects() {
            self.draw_part(picture, *part);
        }
        (damage.rects().to_vec(), zones)
    }

    /// Only finds out where the user can do something.
    pub fn lay_out<M: Clone>(
        &mut self,
        (width, height): (i32, i32),
        root: &Element<M>,
        doing: &mut Doing,
    ) -> Vec<Zone<M>> {
        self.make(Rect::new(0, 0, width, height), root, doing, None)
            .1
    }

    /// Says in words what can be seen now.
    pub fn describe<M: Clone>(
        &mut self,
        (width, height): (i32, i32),
        root: &Element<M>,
        doing: &mut Doing,
    ) -> Description {
        self.said = Some(Vec::new());
        self.make(Rect::new(0, 0, width, height), root, doing, None);
        let mut all = Description::default();
        for said in self.said.take().unwrap_or_default() {
            // What is scrolled away cannot be clicked, either.
            if let Some(seen) = said.area.intersection(said.clip) {
                let size = (seen.width, seen.height);
                all.add((seen.x, seen.y), size, said.kind, &said.text, &said.more);
            }
        }
        all
    }

    fn make<M: Clone>(
        &mut self,
        whole: Rect,
        root: &Element<M>,
        doing: &mut Doing,
        below: Option<Paint>,
    ) -> (Vec<Item>, Vec<Zone<M>>) {
        let mut layout = Layout {
            scale: scale(&self.theme),
            theme: &self.theme,
            fonts: &mut self.fonts,
            scaled: &mut self.scaled,
            texts: &mut self.texts,
            said: &mut self.said,
            doing,
            items: Vec::new(),
            zones: Vec::new(),
            clip: whole,
            scroll: None,
            is_off: false,
        };
        if let Some(paint) = below {
            layout.add(whole, |color| Shape::Fill(0, color), paint);
        }
        layout.place(root, whole, 0);
        (layout.items, layout.zones)
    }

    fn draw_part(&mut self, picture: &mut Picture, part: Rect) {
        for y in part.y..part.bottom() {
            let start = y as usize * picture.width as usize;
            picture.pixels[start + part.x as usize..start + part.right() as usize].fill(0);
        }
        for item in &self.items {
            let Some(clip) = part.intersection(item.clip) else {
                continue;
            };
            let area = item.area;
            match &item.shape {
                Shape::Fill(radius, color) => {
                    shapes::fill(picture, clip, area, *radius as f32, *color);
                }
                Shape::Frame(radius, thickness, color) => {
                    let (radius, thickness) = (*radius as f32, *thickness as f32);
                    shapes::frame(picture, clip, area, radius, thickness, *color);
                }
                Shape::Shadow(radius, size, color) => {
                    shapes::shadow(picture, clip, area, *radius as f32, *size, *color);
                }
                Shape::Text(line, place, color) => {
                    self.fonts.draw(picture, clip, line, *place, *color);
                }
                Shape::Icon(name, size, color) => {
                    let place = (area.x, area.y);
                    self.icons.draw(picture, clip, name, *size, place, *color);
                }
                Shape::Picture(source) => draw_picture(picture, clip, source, area),
            }
        }
    }
}

fn scale(theme: &Theme) -> f32 {
    theme.text_size / USUAL_TEXT
}

/// A length of an element in pixels.
pub(crate) fn pixels(theme: &Theme, length: i32) -> i32 {
    (length as f32 * scale(theme)).round() as i32
}

fn draw_picture(picture: &mut Picture, clip: Rect, source: &Picture, area: Rect) {
    let area = Rect::new(area.x, area.y, source.width, source.height);
    let Some(part) = clip.intersection(area) else {
        return;
    };
    for y in part.y..part.bottom() {
        let from = (y - area.y) as usize * source.width as usize + (part.x - area.x) as usize;
        let to = y as usize * picture.width as usize + part.x as usize;
        let width = part.width as usize;
        let pixels = picture.pixels[to..to + width].iter_mut();
        pixels
            .zip(&source.pixels[from..from + width])
            .for_each(|(pixel, new)| *pixel = over(*new, *pixel));
    }
}

/// Finds where two lists differ. What is before and after the changes is the same in both.
fn compare(old: &[Item], new: &[Item], damage: &mut Region) {
    let mut add = |item: &Item| {
        let more = match item.shape {
            Shape::Shadow(_, size, _) => size,
            // Characters may reach out of their line.
            Shape::Text(..) => 3,
            _ => 0,
        };
        let area = item.area;
        let area = Rect::new(
            area.x - more,
            area.y - more,
            area.width + 2 * more,
            area.height + 2 * more,
        );
        if let Some(seen) = area.intersection(item.clip) {
            damage.add(seen);
        }
    };
    let same = |(one, two): &(&Item, &Item)| one == two;
    if old.len() == new.len() {
        for (one, two) in old.iter().zip(new).filter(|pair| !same(pair)) {
            add(one);
            add(two);
        }
        return;
    }
    let first = old.iter().zip(new).take_while(same).count();
    let (old, new) = (&old[first..], &new[first..]);
    let last = old.iter().rev().zip(new.iter().rev());
    let last = last.take_while(same).count();
    old[..old.len() - last].iter().for_each(&mut add);
    new[..new.len() - last].iter().for_each(&mut add);
}

struct Layout<'a, M> {
    scale: f32,
    theme: &'a Theme,
    fonts: &'a mut Fonts,
    texts: &'a mut Texts,
    scaled: &'a mut Scaled,
    said: &'a mut Option<Vec<Said>>,
    doing: &'a mut Doing,
    items: Vec<Item>,
    zones: Vec<Zone<M>>,
    clip: Rect,
    scroll: Option<Id>,
    is_off: bool,
}

fn child_id<M>(parent: Id, number: usize, child: &Element<M>) -> Id {
    // The same in every run, so that nothing depends on chance.
    let mut hasher = std::hash::DefaultHasher::new();
    parent.hash(&mut hasher);
    match &child.name {
        Some(name) => name.hash(&mut hasher),
        None => number.hash(&mut hasher),
    }
    hasher.finish()
}

fn aligned(align: Align, room: i32, size: i32) -> i32 {
    match align {
        Align::Start => 0,
        Align::Middle => (room - size) / 2,
        Align::End => room - size,
    }
}

impl<M: Clone> Layout<'_, M> {
    fn px(&self, length: i32) -> i32 {
        (length as f32 * self.scale).round() as i32
    }

    fn color(&self, paint: Paint) -> u32 {
        let color = self.theme.color(paint);
        if self.is_off { fade(color, OFF) } else { color }
    }

    fn add(&mut self, area: Rect, shape: impl FnOnce(u32) -> Shape, paint: Paint) {
        let shape = shape(self.color(paint));
        self.items.push(Item {
            clip: self.clip,
            area,
            shape,
        });
    }

    /// Notes what an element says, if somebody wants to know.
    fn say(&mut self, area: Rect, kind: &'static str, text: &str, more: &str) {
        let clip = self.clip;
        if let Some(said) = self.said {
            said.push(Said {
                area,
                clip,
                kind,
                text: text.into(),
                more: more.into(),
            });
        }
    }

    /// A button says what is written on it, and only without that the name of its icon.
    fn say_button(&mut self, area: Rect, first: usize, id: Id, (label, is_chosen): (Option<&str>, bool)) {
        let has_focus = self.doing.is_marked && self.doing.focus == Some(id);
        let clip = self.clip;
        let Some(said) = self.said else {
            return;
        };
        let (mut words, mut icons, mut rest) = (Vec::new(), Vec::new(), Vec::new());
        for said in said.drain(first..) {
            match said.kind {
                "text" => words.push(said.text),
                "icon" => icons.push(said.text),
                _ => rest.push(said),
            }
        }
        // This is how all programs show which one of several is chosen.
        let has_name = label.is_some() || !words.is_empty();
        let is_chosen = is_chosen || has_name && icons.iter().any(|it| it == "check");
        if let Some(label) = label {
            words = vec![label.into()];
        } else if words.is_empty() {
            words = icons;
        }
        said.push(Said {
            area,
            clip,
            kind: "button",
            text: words.join(" "),
            more: match (is_chosen, has_focus) {
                (true, true) => "chosen focused",
                (true, false) => "chosen",
                (false, true) => "focused",
                (false, false) => "",
            }
            .into(),
        });
        // Those inside of it are above it.
        said.append(&mut rest);
    }

    fn text_size(&self, size: f32) -> f32 {
        // Quarters of a pixel, so that not every size has shapes of its own.
        (size * self.scale * 4.0).round() / 4.0
    }

    fn line_height(&self, size: f32) -> i32 {
        (self.text_size(size) * 1.4).ceil() as i32
    }

    /// The size of an element without anything around it, if there is this much room.
    fn content_size(&mut self, element: &Element<M>, room: (i32, i32)) -> (i32, i32) {
        match &element.kind {
            Kind::Space => (0, 0),
            Kind::Row(children) => {
                let widths = self.shares(element, children, room, true);
                let sizes = children.iter().zip(&widths);
                let heights = sizes.map(|(child, width)| self.size(child, (*width, room.1)).1);
                let height = heights.max().unwrap_or(0);
                (self.total(element, &widths), height)
            }
            Kind::Column(children) => {
                let sizes: Vec<(i32, i32)> =
                    children.iter().map(|it| self.size(it, room)).collect();
                let heights: Vec<i32> = sizes.iter().map(|it| it.1).collect();
                let width = sizes.iter().map(|it| it.0).max().unwrap_or(0);
                (width, self.total(element, &heights))
            }
            Kind::Layers(children) => children.iter().fold((0, 0), |size, child| {
                let new = self.size(child, room);
                (size.0.max(new.0), size.1.max(new.1))
            }),
            Kind::Text {
                text,
                style,
                size,
                wraps,
                ..
            } => {
                let font = (*style, self.text_size(*size));
                let lines = self.texts.get(self.fonts, font, text, room.0, *wraps);
                let width = lines.iter().map(|line| line.width.ceil() as i32).max();
                let height = self.line_height(*size) * lines.len() as i32;
                (width.unwrap_or(0), height)
            }
            Kind::Icon(_, size, _) => (self.px(*size), self.px(*size)),
            Kind::Picture(picture, None) => (picture.width, picture.height),
            Kind::Picture(_, Some(size)) => (self.px(*size), self.px(*size)),
            Kind::Field { .. } => (self.px(160), self.line_height(USUAL_TEXT)),
            Kind::Editor(..) => (self.px(160), self.line_height(USUAL_TEXT) * 4),
            Kind::Slider(..) => (self.px(120), self.px(20)),
            Kind::Scroll(child) => self.size(child, room),
            Kind::List { count, height, .. } => {
                let height = i64::from(self.px(*height)) * *count as i64;
                (room.0, height.min(i64::from(room.1)) as i32)
            }
        }
    }

    /// The size that an element wants, which is never more than the room.
    fn size(&mut self, element: &Element<M>, room: (i32, i32)) -> (i32, i32) {
        let [top, right, bottom, left] = element.padding.map(|it| self.px(it));
        let limit = |length: Length, room: i32, scale: f32| match length {
            Length::Fixed(size) => ((size as f32 * scale).round() as i32).min(room),
            _ => room,
        };
        let outer = (
            limit(element.width, room.0, self.scale),
            limit(element.height, room.1, self.scale),
        );
        if let (Length::Fixed(_), Length::Fixed(_)) = (element.width, element.height) {
            return outer;
        }
        let inner = (
            (outer.0 - left - right).max(0),
            (outer.1 - top - bottom).max(0),
        );
        let content = self.content_size(element, inner);
        let pick = |length, outer: i32, content: i32| match length {
            Length::Fixed(_) => outer,
            _ => content.min(outer),
        };
        (
            pick(element.width, outer.0, content.0 + left + right),
            pick(element.height, outer.1, content.1 + top + bottom),
        )
    }

    fn total(&self, element: &Element<M>, lengths: &[i32]) -> i32 {
        let gaps = lengths.len().saturating_sub(1) as i32 * self.px(element.gap);
        lengths.iter().sum::<i32>() + gaps
    }

    /// How long each child is in the direction in which they follow each other. Fixed ones come
    /// first, then the others get what they need, and at last some get all that is left.
    fn shares(
        &mut self,
        element: &Element<M>,
        children: &[Element<M>],
        room: (i32, i32),
        is_row: bool,
    ) -> Vec<i32> {
        let mut lengths = vec![0; children.len()];
        let gaps = self.total(element, &lengths);
        let mut rest = if is_row { room.0 } else { room.1 } - gaps;
        let length = |child: &Element<M>| if is_row { child.width } else { child.height };
        for is_fixed in [true, false] {
            for (child, place) in children.iter().zip(&mut lengths) {
                let is_wanted = match length(child) {
                    Length::Fixed(_) => is_fixed,
                    Length::Fit => !is_fixed,
                    Length::Fill => false,
                };
                if is_wanted {
                    let rest_of_room = rest.max(0);
                    *place = match is_row {
                        true => self.size(child, (rest_of_room, room.1)).0,
                        false => self.size(child, (room.0, rest_of_room)).1,
                    };
                    rest -= *place;
                }
            }
        }
        let is_open = |child: &&Element<M>| length(child) == Length::Fill;
        let mut count = children.iter().filter(is_open).count() as i32;
        for (child, place) in children.iter().zip(&mut lengths) {
            if is_open(&child) {
                *place = rest.max(0) / count;
                rest -= *place;
                count -= 1;
            }
        }
        lengths
    }

    /// Puts an element and all in it into an area.
    fn place(&mut self, element: &Element<M>, area: Rect, id: Id) {
        let was_off = self.is_off;
        self.is_off |= element.is_off;
        let radius = self.px(element.radius);
        if element.has_shadow {
            let size = self.px(SHADOW);
            let shadow = Paint::Own(0x5000_0000);
            self.add(area, |color| Shape::Shadow(radius, size, color), shadow);
        }
        if let Some(paint) = element.fill {
            self.add(area, |color| Shape::Fill(radius, color), paint);
        }
        let is_button = !self.is_off
            && (element.click.is_some()
                || element.second_click.is_some()
                || element.press.is_some()
                || element.wheel.is_some()
                || element.files.is_some());
        if is_button {
            self.zone(element, area, id, Act::Button);
            let is_hovered = self.doing.hovered == Some(id);
            let paint = match self.doing.pressed {
                Some(pressed) if pressed == id && is_hovered => Some(Paint::Pressed),
                None if is_hovered && (element.click.is_some() || element.press.is_some()) => {
                    Some(Paint::Hovered)
                }
                _ => None,
            };
            if let Some(paint) = paint.filter(|_| !element.is_quiet) {
                self.add(area, |color| Shape::Fill(radius, color), paint);
            }
        }
        if element.takes_focus && self.doing.wanted != Some(id) {
            self.doing.wanted = Some(id);
            self.doing.focus = Some(id);
            if let Kind::Field { value, .. } = &element.kind {
                self.doing.cursor = Cursor::end(value);
            }
        }
        let has_focus = !self.is_off && self.doing.focus == Some(id);
        let is_field = matches!(element.kind, Kind::Field { .. });
        let marked = match is_field {
            true => has_focus && element.border.is_some(),
            false => has_focus && self.doing.is_marked,
        };
        let is_taker = is_button && self.doing.taker == Some(id);
        let border = match marked || is_taker {
            true => Some((Paint::Accent, 2)),
            false => element.border.map(|paint| (paint, 1)),
        };
        if let Some((paint, thickness)) = border {
            let thickness = self.px(thickness).max(1);
            self.add(area, |color| Shape::Frame(radius, thickness, color), paint);
        }

        let [top, right, bottom, left] = element.padding.map(|it| self.px(it));
        let inner = Rect::new(
            area.x + left,
            area.y + top,
            (area.width - left - right).max(0),
            (area.height - top - bottom).max(0),
        );
        let first = self.said.as_ref().map_or(0, Vec::len);
        self.place_content(element, area, inner, id);
        let is_pressed = element.click.is_some() || element.press.is_some();
        if is_button && is_pressed {
            let is_chosen = element.fill == Some(Paint::Chosen);
            self.say_button(area, first, id, (element.label.as_deref(), is_chosen));
        }
        self.is_off = was_off;
    }

    fn zone(&mut self, element: &Element<M>, area: Rect, id: Id, act: Act<M>) {
        self.zones.push(Zone {
            id,
            area,
            clip: self.clip,
            scroll: self.scroll,
            act,
            click: element.click.clone(),
            second_click: element.second_click.clone(),
            press: element.press.clone(),
            wheel: element.wheel.clone(),
            release: element.release.clone(),
            pull: element.pull.clone(),
            files: element.files.clone(),
        });
    }

    fn place_content(&mut self, element: &Element<M>, area: Rect, inner: Rect, id: Id) {
        match &element.kind {
            Kind::Space => {}
            Kind::Row(children) => self.place_children(element, children, inner, id, true),
            Kind::Column(children) => self.place_children(element, children, inner, id, false),
            Kind::Layers(children) => {
                for (number, child) in children.iter().enumerate() {
                    let size = self.size(child, (inner.width, inner.height));
                    let pick = |length, room, size| match length {
                        Length::Fill => room,
                        _ => size,
                    };
                    let width = pick(child.width, inner.width, size.0);
                    let height = pick(child.height, inner.height, size.1);
                    let x = inner.x + aligned(element.across, inner.width, width);
                    let y = inner.y + aligned(element.along, inner.height, height);
                    let mut area = Rect::new(x, y, width, height);
                    if let Some((x, y)) = child.place {
                        let most = (inner.right() - width, inner.bottom() - height);
                        area.x = self.px(x).min(most.0).max(inner.x);
                        area.y = self.px(y).min(most.1).max(inner.y);
                    }
                    self.place(child, area, child_id(id, number, child));
                }
            }
            Kind::Text {
                text,
                style,
                size,
                paint,
                wraps,
            } => {
                let more = if self.is_off { "off" } else { "" };
                if !text.trim().is_empty() {
                    self.say(inner, "text", text, more);
                }
                let font = (*style, self.text_size(*size));
                let lines = self.texts.get(self.fonts, font, text, inner.width, *wraps);
                let height = self.line_height(*size);
                let mut area = Rect::new(inner.x, inner.y, inner.width, height);
                for line in lines.iter() {
                    let x = inner.x + aligned(element.along, inner.width, line.width as i32);
                    self.text(line, font, Rect { x, ..area }, *paint);
                    area.y += height;
                }
            }
            Kind::Icon(name, size, paint) => {
                let size = self.px(*size);
                let x = inner.x + (inner.width - size) / 2;
                let y = inner.y + (inner.height - size) / 2;
                let area = Rect::new(x, y, size, size);
                self.say(area, "icon", name, "");
                self.add(area, |color| Shape::Icon(name, size, color), *paint);
            }
            Kind::Picture(picture, size) => {
                let picture = &match size {
                    Some(size) => self.scaled.get(picture, self.px(*size)),
                    None => Rc::clone(picture),
                };
                let x = inner.x + (inner.width - picture.width) / 2;
                let y = inner.y + (inner.height - picture.height) / 2;
                let area = Rect::new(x, y, picture.width, picture.height);
                let shape = Shape::Picture(Rc::clone(picture));
                self.add(area, |_| shape, Paint::Text);
            }
            Kind::Field { .. } => self.place_field(element, area, inner, id),
            Kind::Editor(document, changed) => {
                self.place_editor(element, inner, id, document, changed);
            }
            Kind::Slider(value, change) => {
                let change = Rc::clone(change);
                let knob = self.px(16);
                let middle = inner.y + inner.height / 2;
                let thickness = self.px(4);
                let room = (inner.width - knob).max(0);
                let x = inner.x + (room as f32 * value) as i32;
                let track = Rect::new(inner.x, middle - thickness / 2, inner.width, thickness);
                let done = Rect::new(track.x, track.y, x + knob / 2 - inner.x, thickness);
                let knob = Rect::new(x, middle - knob / 2, knob, knob);
                let round = |radius: i32| move |color| Shape::Fill(radius, color);
                self.add(track, round(thickness / 2), Paint::Border);
                self.add(done, round(thickness / 2), Paint::Accent);
                self.add(knob, round(knob.width / 2), Paint::Accent);
                if !self.is_off {
                    let text = format!("{}%", (value * 100.0).round());
                    self.say(area, "slider", &text, "");
                    self.zone(element, area, id, Act::Slider(*value, change));
                }
            }
            Kind::Scroll(child) => {
                // The bar has its room only if there is more than fits.
                let mut width = inner.width;
                let high = i32::MAX / 4;
                let mut height = self.size(child, (width, high)).1;
                if height > inner.height {
                    width -= self.px(12);
                    height = self.size(child, (width, high)).1;
                }
                let most = (height - inner.height).max(0);
                let offset = self.start_scroll(element, inner, id, most);
                let outside = (self.clip, self.scroll);
                self.clip = self.clip.intersection(inner).unwrap_or_default();
                self.scroll = Some(id);
                let height = height.max(inner.height);
                let area = Rect::new(inner.x, inner.y - offset, width, height);
                self.place(child, area, child_id(id, 0, child));
                (self.clip, self.scroll) = outside;
                self.bar(element, inner, id, offset, most);
            }
            Kind::List {
                count,
                height,
                chosen,
                make,
            } => {
                let height = self.px(*height).max(1);
                let all = (*count as i64 * i64::from(height)).min(1 << 30) as i32;
                let most = (all - inner.height).max(0);
                if let Some(chosen) = chosen.filter(|chosen| chosen < count)
                    && self.doing.revealed.insert(id, chosen) != Some(chosen)
                {
                    let top = chosen as i32 * height;
                    let offset = self.doing.offsets.entry(id).or_default();
                    *offset = (*offset).min(top).max(top + height - inner.height);
                }
                let offset = self.start_scroll(element, inner, id, most);
                let outside = (self.clip, self.scroll);
                self.clip = self.clip.intersection(inner).unwrap_or_default();
                self.scroll = Some(id);
                let bar = if most > 0 { self.px(12) } else { 0 };
                let first = offset / height;
                let last = (offset + inner.height - 1).div_euclid(height);
                for number in first..=last.min(*count as i32 - 1) {
                    let child = make(number as usize);
                    let y = inner.y - offset + number * height;
                    let area = Rect::new(inner.x, y, inner.width - bar, height);
                    self.place(&child, area, child_id(id, number as usize, &child));
                }
                (self.clip, self.scroll) = outside;
                self.bar(element, inner, id, offset, most);
            }
        }
    }

    fn start_scroll(&mut self, element: &Element<M>, area: Rect, id: Id, most: i32) -> i32 {
        let offset = self.doing.offsets.entry(id).or_default();
        *offset = (*offset).clamp(0, most);
        let offset = *offset;
        self.zone(element, area, id, Act::Scroll { most });
        if most > 0 {
            let more = format!("{offset} pixels above, {} below", most - offset);
            self.say(area, "scroll", "", &more);
        }
        offset
    }

    fn bar(&mut self, element: &Element<M>, area: Rect, scroll: Id, offset: i32, most: i32) {
        if most == 0 || area.height < 1 {
            return;
        }
        let id = scroll ^ 1;
        let width = self.px(12);
        let part = area.height as f32 / (area.height + most) as f32;
        let handle = ((area.height as f32 * part) as i32).max(self.px(28).min(area.height));
        let y = ((area.height - handle) as f32 * offset as f32 / most as f32) as i32;
        let is_used = self.doing.hovered == Some(id) || self.doing.pressed == Some(id);
        let (thin, paint) = match is_used {
            true => (self.px(8), Paint::Dim),
            false => (self.px(5), Paint::Border),
        };
        let bar = Rect::new(area.right() - width, area.y, width, area.height);
        let x = bar.x + (width - thin) / 2;
        let shown = Rect::new(x, area.y + y, thin, handle);
        self.add(shown, |color| Shape::Fill(thin / 2, color), paint);
        self.zone(
            element,
            bar,
            id,
            Act::Bar {
                scroll,
                most,
                handle,
            },
        );
    }

    fn text(&mut self, line: &Rc<Line>, (style, size): (Style, f32), area: Rect, paint: Paint) {
        let metrics = self.fonts.metrics(style, size);
        let free = area.height as f32 - metrics.above - metrics.below;
        let y = (area.y as f32 + free / 2.0 + metrics.above).round();
        let area = Rect {
            width: line.width.ceil() as i32,
            ..area
        };
        let shape = |color| Shape::Text(Rc::clone(line), (area.x as f32, y), color);
        self.add(area, shape, paint);
    }

    fn place_children(
        &mut self,
        element: &Element<M>,
        children: &[Element<M>],
        area: Rect,
        id: Id,
        is_row: bool,
    ) {
        let lengths = self.shares(element, children, (area.width, area.height), is_row);
        let room = if is_row { area.width } else { area.height };
        let mut start = aligned(element.along, room, self.total(element, &lengths)).max(0);
        for (number, (child, length)) in children.iter().zip(lengths).enumerate() {
            let (is_open, across) = match is_row {
                true => (child.height == Length::Fill, area.height),
                false => (child.width == Length::Fill, area.width),
            };
            let size = match (is_open, is_row) {
                (true, _) => across,
                (false, true) => self.size(child, (length, across)).1,
                (false, false) => self.size(child, (across, length)).0,
            };
            let other = aligned(element.across, across, size);
            let place = match is_row {
                true => Rect::new(area.x + start, area.y + other, length, size),
                false => Rect::new(area.x + other, area.y + start, size, length),
            };
            self.place(child, place, child_id(id, number, child));
            start += length + self.px(element.gap);
        }
    }

    fn place_editor(
        &mut self,
        element: &Element<M>,
        area: Rect,
        id: Id,
        document: &Rc<RefCell<Document>>,
        changed: &M,
    ) {
        let mut text = document.borrow_mut();
        let font = (Style::Mono, self.text_size(USUAL_TEXT));
        let height = self.line_height(USUAL_TEXT).max(1);
        let width = self.fonts.metrics(font.0, font.1).width.max(1.0);
        let gap = self.px(8);
        let bar = self.px(12);
        // The numbers of the lines have some room for more of them.
        let digits = text.lines().len().to_string().len().max(3);
        let numbers = (digits as f32 * width).ceil() as i32;
        let start = Point::new(area.x + numbers + 2 * gap, area.y + self.px(4));
        let room = (area.right() - bar - start.x).max(0);
        let columns = (room as f32 / width) as usize;
        let count = ((area.bottom() - start.y) / height).max(1) as usize;

        // The bar counts lines, because nobody knows how many rows there are.
        let line_count = text.lines().len();
        let unit = height.min(i32::MAX / 4 / line_count.max(1) as i32).max(1);
        let offset = self.doing.offsets.get(&id).copied();
        if let Some(offset) = offset.filter(|it| it / unit != text.top_line() as i32)
            && self.doing.pressed == Some(id ^ 1)
        {
            text.scroll_to((offset / unit) as usize);
        }
        let rows = text.rows(columns, count);
        let offset = text.top_line() as i32 * unit;
        // More could be scrolled than there are lines, if the last one is very long.
        let most = text.last_top().0.max(text.top_line()) as i32 * unit;
        self.doing.offsets.insert(id, offset);

        let outside = self.clip;
        self.clip = self.clip.intersection(area).unwrap_or_default();
        let has_focus = !self.is_off && self.doing.focus == Some(id);
        let cursor = text.cursor();
        let marked = text.marked();
        let has_marked = text.has_marked();
        for (number, row) in rows.iter().enumerate() {
            let y = start.y + number as i32 * height;
            let line = text.lines()[row.line].clone();
            let is_last = row.part.end == line.len();
            let shown = &line[row.part.clone()];
            // The places in this row where something of the line starts and ends.
            let x = |at: usize| {
                let at = at.clamp(row.part.start, row.part.end) - row.part.start;
                start.x + (width_from(&shown[..at], 0) as f32 * width).round() as i32
            };
            if row.line == cursor.line && has_focus && !has_marked {
                let area = Rect::new(area.x, y, area.width - bar, height);
                self.add(area, |color| Shape::Fill(0, color), Paint::Hovered);
            }
            for part in text.found_in(row.line) {
                if part.end > row.part.start && part.start < row.part.end {
                    let area = Rect::new(x(part.start), y, x(part.end) - x(part.start), height);
                    self.add(area, |color| Shape::Fill(3, color), Paint::Found);
                }
            }
            let (from, to) = (
                Place::new(row.line, row.part.start),
                Place::new(row.line, row.part.end),
            );
            if has_marked && marked.start <= to && marked.end >= from {
                let left = if marked.start < from {
                    start.x
                } else {
                    x(marked.start.at)
                };
                let right = match marked.end > to {
                    // The break between two lines is marked, too.
                    true if is_last => x(row.part.end) + width as i32 / 2,
                    true => x(row.part.end),
                    false => x(marked.end.at),
                };
                let area = Rect::new(left, y, (right - left).max(0), height);
                self.add(area, |color| Shape::Fill(2, color), Paint::Chosen);
            }
            if row.part.start == 0 {
                let number = (row.line + 1).to_string();
                let line =
                    Rc::clone(&self.texts.get(self.fonts, font, &number, i32::MAX, false)[0]);
                let left = area.x + gap + numbers - line.width as i32;
                self.text(&line, font, Rect::new(left, y, numbers, height), Paint::Dim);
            }

            // Pieces with one color each. Characters that a font may not have stand alone, so that
            // what is after them is at its place.
            let mut at = 0;
            for (len, kind) in text.colors(row.line) {
                let piece = at.max(row.part.start)..(at + len).min(row.part.end);
                at += len;
                if piece.is_empty() {
                    continue;
                }
                let paint = match kind {
                    Code::Plain => Paint::Text,
                    Code::Keyword => Paint::Keyword,
                    Code::Text | Code::Added => Paint::Literal,
                    Code::Number => Paint::Number,
                    Code::Comment => Paint::Dim,
                    Code::Removed => Paint::Danger,
                    Code::Place => Paint::Accent,
                };
                let mut place = piece.start;
                let rest = &line[piece];
                let is_usual = |it: char| (' '..='~').contains(&it);
                for part in rest.split_inclusive(|it| !is_usual(it)) {
                    let usual = part.trim_end_matches(|it| !is_usual(it));
                    for part in [usual, &part[usual.len()..]] {
                        if !part.trim().is_empty() {
                            let laid_out = self.texts.get(self.fonts, font, part, i32::MAX, false);
                            let area = Rect::new(x(place), y, room, height);
                            self.text(&laid_out[0], font, area, paint);
                        }
                        place += part.len();
                    }
                }
            }
            // At the end of a row that goes on, the cursor is at the start of the next one.
            let is_here = row.line == cursor.line
                && row.part.start <= cursor.at
                && (cursor.at < row.part.end || is_last && cursor.at == row.part.end);
            if has_focus && is_here {
                let area = Rect::new(x(cursor.at), y, self.px(2).max(1), height);
                self.add(area, |color| Shape::Fill(0, color), Paint::Accent);
            }
        }
        let shown: Vec<&str> = rows
            .iter()
            .map(|row| &text.lines()[row.line][row.part.clone()])
            .collect();
        let shown = if self.said.is_some() { shown.join(" ⏎ ") } else { String::new() };
        let more = format!(
            "{}cursor in line {} of {}",
            if has_focus { "focused, " } else { "" },
            cursor.line + 1,
            line_count
        );
        drop(text);
        self.clip = outside;
        self.say(area, "editor", &shown, &more);
        if !self.is_off {
            let act = Act::Editor {
                document: Rc::clone(document),
                changed: changed.clone(),
                start,
                cell: (width, height),
            };
            self.zone(element, area, id, act);
        }
        self.bar(element, area, id, offset, most);
    }

    fn place_field(&mut self, element: &Element<M>, area: Rect, inner: Rect, id: Id) {
        let Kind::Field {
            value,
            hint,
            change,
            submit,
            is_secret,
        } = &element.kind
        else {
            return;
        };
        let font = (Style::Plain, self.text_size(USUAL_TEXT));
        let shown = shown_text(value, *is_secret);
        let line = self.texts.get(self.fonts, font, &shown, i32::MAX, false);
        let line = &line[0];
        let has_focus = !self.is_off && self.doing.focus == Some(id);
        let outside = self.clip;
        self.clip = self.clip.intersection(inner).unwrap_or_default();
        let height = self.line_height(USUAL_TEXT);
        let y = inner.y + (inner.height - height) / 2;
        let mut start = inner.x;
        if has_focus {
            self.doing.cursor = match self.doing.is_at_end {
                true => Cursor::end(value),
                false => self.doing.cursor.within(value),
            };
            let cursor = self.doing.cursor;
            let x = |at: usize| place_in(line, shown_place(value, at, *is_secret)).round() as i32;
            let at = x(cursor.at);
            let thickness = self.px(2).max(1);
            // The cursor is seen, and there is no gap at the end.
            let most = (line.width.ceil() as i32 + thickness - inner.width).max(0);
            let shift = self.doing.shift.min(at).max(at + thickness - inner.width);
            self.doing.shift = shift.clamp(0, most);
            start -= self.doing.shift;
            if !cursor.is_empty() {
                let marked = cursor.marked();
                let (from, to) = (x(marked.start), x(marked.end));
                let area = Rect::new(start + from, y, to - from, height);
                self.add(area, |color| Shape::Fill(2, color), Paint::Chosen);
            }
            let area = Rect::new(start + at, y, thickness, height);
            self.add(area, |color| Shape::Fill(0, color), Paint::Accent);
        }
        let area_of_text = Rect::new(start, y, inner.width, height);
        if value.is_empty() {
            let hint = self.texts.get(self.fonts, font, hint, inner.width, false);
            let beside_cursor = Rect {
                x: start + self.px(2),
                ..area_of_text
            };
            self.text(&hint[0], font, beside_cursor, Paint::Dim);
        } else {
            self.text(line, font, area_of_text, Paint::Text);
        }
        self.clip = outside;
        // Nobody else learns a password, not even how long it is.
        let (kind, said) = match is_secret {
            true => ("secret", ""),
            false => ("field", &**value),
        };
        let mut more = String::from(if has_focus { "focused" } else { "" });
        if value.is_empty() && !hint.is_empty() {
            more.push_str(&format!(" empty (its hint: {})", hint.replace(['\n', '"'], " ")));
        }
        self.say(area, kind, said, more.trim());
        if !self.is_off {
            let act = Act::Field {
                value: value.clone(),
                change: Rc::clone(change),
                submit: submit.clone(),
                is_secret: *is_secret,
                line: Rc::clone(line),
                start,
            };
            self.zone(element, area, id, act);
        }
    }
}

const DOT: &str = "•";

fn shown_text(value: &str, is_secret: bool) -> String {
    match is_secret {
        true => DOT.repeat(value.chars().count()),
        false => value.into(),
    }
}

/// Where a place in the value is in what the field shows.
fn shown_place(value: &str, at: usize, is_secret: bool) -> usize {
    match is_secret {
        true => value[..at].chars().count() * DOT.len(),
        false => at,
    }
}

fn place_in(line: &Line, at: usize) -> f32 {
    let stop = line.stops().iter().find(|(place, _)| *place >= at);
    stop.map_or(line.width, |(_, x)| *x)
}

/// The place in the value that is closest to this one in the window.
pub(crate) fn place_at(value: &str, line: &Line, is_secret: bool, x: f32) -> usize {
    let end = (shown_place(value, value.len(), is_secret), line.width);
    let stops = line.stops().iter().copied().chain([end]);
    let far = |stop: &(usize, f32)| (stop.1 - x).abs();
    let place = stops.min_by(|one, two| far(one).total_cmp(&far(two)));
    let place = place.map_or(0, |(place, _)| place);
    match is_secret {
        true => {
            let count = place / DOT.len();
            let place = value.char_indices().nth(count);
            place.map_or(value.len(), |(place, _)| place)
        }
        false => place,
    }
}
