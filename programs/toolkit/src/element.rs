//! What a program wants to show. It makes all of it again after every change, and only what looks
//! different is drawn.

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use ristux_drawing::{paint::Picture, shapes, text::Style};

use ristux_window::Held;

use crate::{document::Document, theme::Paint};

/// The size on one axis.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Length {
    /// As much as it needs.
    #[default]
    Fit,
    /// All that others leave.
    Fill,
    /// In pixels.
    Fixed(i32),
}

/// Where something is that is smaller than its place.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Align {
    #[default]
    Start,
    Middle,
    End,
}

pub(crate) type Change<T, M> = Rc<dyn Fn(T) -> M>;
pub(crate) type Press<M> = Rc<dyn Fn(Held, u32) -> M>;
type Make<M> = Box<dyn Fn(usize) -> Element<M>>;

pub(crate) enum Kind<M> {
    Space,
    Row(Vec<Element<M>>),
    Column(Vec<Element<M>>),
    /// On top of each other.
    Layers(Vec<Element<M>>),
    Text {
        text: String,
        style: Style,
        /// For a usual text size of 14.
        size: f32,
        paint: Paint,
        wraps: bool,
    },
    Icon(&'static str, i32, Paint),
    /// With a size for icons. Others are drawn as they are.
    Picture(Rc<Picture>, Option<i32>),
    Field {
        value: String,
        hint: String,
        change: Change<String, M>,
        submit: Option<M>,
        is_secret: bool,
    },
    /// Text with many lines. The message tells that it is another one.
    Editor(Rc<RefCell<Document>>, M),
    /// A value from 0 to 1.
    Slider(f32, Change<f32, M>),
    Scroll(Box<Element<M>>),
    /// Rows of the same height. Only those that can be seen are made.
    List {
        count: usize,
        height: i32,
        chosen: Option<usize>,
        make: Make<M>,
    },
}

pub struct Element<M> {
    pub(crate) kind: Kind<M>,
    pub(crate) width: Length,
    pub(crate) height: Length,
    /// Top, right, bottom, and left.
    pub(crate) padding: [i32; 4],
    pub(crate) gap: i32,
    /// Where the children are, along and across the direction in which they follow each other.
    pub(crate) along: Align,
    pub(crate) across: Align,
    pub(crate) fill: Option<Paint>,
    pub(crate) border: Option<Paint>,
    pub(crate) radius: i32,
    pub(crate) has_shadow: bool,
    pub(crate) click: Option<M>,
    pub(crate) second_click: Option<Change<(i32, i32), M>>,
    pub(crate) place: Option<(i32, i32)>,
    pub(crate) press: Option<Press<M>>,
    pub(crate) wheel: Option<Change<i32, M>>,
    pub(crate) release: Option<M>,
    pub(crate) pull: Option<M>,
    pub(crate) files: Option<Change<(Vec<PathBuf>, bool), M>>,
    /// Something that stays the same when its place in a list changes.
    pub(crate) name: Option<String>,
    /// What it is called for those who do not see it.
    pub(crate) label: Option<String>,
    pub(crate) takes_focus: bool,
    pub(crate) is_off: bool,
    pub(crate) is_quiet: bool,
}

impl<M> Element<M> {
    fn new(kind: Kind<M>) -> Self {
        Self {
            kind,
            width: Length::Fit,
            height: Length::Fit,
            padding: [0; 4],
            gap: 0,
            along: Align::Start,
            across: Align::Start,
            fill: None,
            border: None,
            radius: 0,
            has_shadow: false,
            click: None,
            second_click: None,
            place: None,
            press: None,
            wheel: None,
            release: None,
            pull: None,
            files: None,
            name: None,
            label: None,
            takes_focus: false,
            is_off: false,
            is_quiet: false,
        }
    }

    pub fn width(mut self, width: Length) -> Self {
        self.width = width;
        self
    }

    pub fn height(mut self, height: Length) -> Self {
        self.height = height;
        self
    }

    pub fn fill_all(self) -> Self {
        self.width(Length::Fill).height(Length::Fill)
    }

    pub fn wide(self) -> Self {
        self.width(Length::Fill)
    }

    pub fn size(self, width: i32, height: i32) -> Self {
        self.width(Length::Fixed(width))
            .height(Length::Fixed(height))
    }

    /// At the top and bottom, and at the sides.
    pub fn padding(mut self, along: i32, across: i32) -> Self {
        self.padding = [along, across, along, across];
        self
    }

    pub fn gap(mut self, gap: i32) -> Self {
        self.gap = gap;
        self
    }

    pub fn along(mut self, along: Align) -> Self {
        self.along = along;
        self
    }

    pub fn across(mut self, across: Align) -> Self {
        self.across = across;
        self
    }

    /// Children are in the middle on both axes.
    pub fn centered(self) -> Self {
        self.along(Align::Middle).across(Align::Middle)
    }

    pub fn fill(mut self, paint: Paint) -> Self {
        self.fill = Some(paint);
        self
    }

    pub fn border(mut self, paint: Paint) -> Self {
        self.border = Some(paint);
        self
    }

    pub fn radius(mut self, radius: i32) -> Self {
        self.radius = radius;
        self
    }

    pub fn shadow(mut self) -> Self {
        self.has_shadow = true;
        self
    }

    pub fn on_click(mut self, message: M) -> Self {
        self.click = Some(message);
        self
    }

    /// Hears of the right button, and where that was in the window.
    pub fn on_second_click(mut self, click: impl Fn((i32, i32)) -> M + 'static) -> Self {
        self.second_click = Some(Rc::new(click));
        self
    }

    /// In `layers`, puts it at a place of the window, or as close to it as there is room.
    pub fn at(mut self, place: (i32, i32)) -> Self {
        self.place = Some(place);
        self
    }

    /// Hears of the button as soon as it is pressed, with the keys that are held and the number of
    /// the click, when there are several quickly after each other.
    pub fn on_press(mut self, press: impl Fn(Held, u32) -> M + 'static) -> Self {
        self.press = Some(Rc::new(press));
        self
    }

    pub fn on_wheel(mut self, change: impl Fn(i32) -> M + 'static) -> Self {
        self.wheel = Some(Rc::new(change));
        self
    }

    /// Hears that the button was let go where it was pressed, when nothing was pulled.
    pub fn on_release(mut self, message: M) -> Self {
        self.release = Some(message);
        self
    }

    /// Hears that the user starts to pull this somewhere. Then `Window::pull` says what it is.
    pub fn on_pull(mut self, message: M) -> Self {
        self.pull = Some(message);
        self
    }

    /// Takes files that are pulled here, and hears whether they should be moved.
    pub fn on_files(mut self, change: impl Fn(Vec<PathBuf>, bool) -> M + 'static) -> Self {
        self.files = Some(Rc::new(move |(files, is_move)| change(files, is_move)));
        self
    }

    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Says what it is to those who do not see it, such as a model. Buttons with only an icon need
    /// this.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// The keyboard writes here when it appears.
    pub fn focused(mut self) -> Self {
        self.takes_focus = true;
        self
    }

    /// It looks the same while the pointer is on it.
    pub fn quiet(mut self) -> Self {
        self.is_quiet = true;
        self
    }

    /// Without a border, a field does not show that it has the keyboard, either.
    pub fn no_border(mut self) -> Self {
        self.border = None;
        self
    }

    /// It can be seen, but not used.
    pub fn off(mut self, is_off: bool) -> Self {
        self.is_off = is_off;
        self
    }

    pub fn paint(mut self, new: Paint) -> Self {
        if let Kind::Text { paint, .. } | Kind::Icon(_, _, paint) = &mut self.kind {
            *paint = new;
        }
        self
    }

    pub fn text_size(mut self, new: f32) -> Self {
        if let Kind::Text { size, .. } = &mut self.kind {
            *size = new;
        }
        self
    }

    pub fn style(mut self, new: Style) -> Self {
        if let Kind::Text { style, .. } = &mut self.kind {
            *style = new;
        }
        self
    }

    /// Long text goes on in the next line, and is not cut off.
    pub fn wrapped(mut self) -> Self {
        if let Kind::Text { wraps, .. } = &mut self.kind {
            *wraps = true;
        }
        self
    }

    pub fn submit(mut self, message: M) -> Self {
        if let Kind::Field { submit, .. } = &mut self.kind {
            *submit = Some(message);
        }
        self
    }

    /// Only dots are shown.
    pub fn secret(mut self) -> Self {
        if let Kind::Field { is_secret, .. } = &mut self.kind {
            *is_secret = true;
        }
        self
    }
}

pub fn space<M>() -> Element<M> {
    Element::new(Kind::Space)
}

pub fn row<M>(children: impl IntoIterator<Item = Element<M>>) -> Element<M> {
    let children = children.into_iter().collect();
    Element::new(Kind::Row(children)).across(Align::Middle)
}

pub fn column<M>(children: impl IntoIterator<Item = Element<M>>) -> Element<M> {
    Element::new(Kind::Column(children.into_iter().collect()))
}

pub fn layers<M>(children: impl IntoIterator<Item = Element<M>>) -> Element<M> {
    Element::new(Kind::Layers(children.into_iter().collect()))
}

pub fn text<M>(text: impl Into<String>) -> Element<M> {
    Element::new(Kind::Text {
        text: text.into(),
        style: Style::Plain,
        size: 14.0,
        paint: Paint::Text,
        wraps: false,
    })
}

pub fn title<M>(title: impl Into<String>) -> Element<M> {
    text(title).style(Style::Strong)
}

pub fn icon<M>(name: &str, size: i32) -> Element<M> {
    Element::new(Kind::Icon(shapes::icon(name), size, Paint::Text))
}

pub fn picture<M>(picture: Rc<Picture>) -> Element<M> {
    Element::new(Kind::Picture(picture, None))
}

/// An icon with colors of its own, in any size.
pub fn icon_picture<M>(picture: Rc<Picture>, size: i32) -> Element<M> {
    Element::new(Kind::Picture(picture, Some(size)))
}

pub fn scroll<M>(child: Element<M>) -> Element<M> {
    Element::new(Kind::Scroll(Box::new(child))).fill_all()
}

/// Rows of the same height, of which there may be very many. The chosen one is scrolled to when it
/// is another one than before.
pub fn list<M>(
    count: usize,
    height: i32,
    chosen: Option<usize>,
    make: impl Fn(usize) -> Element<M> + 'static,
) -> Element<M> {
    Element::new(Kind::List {
        count,
        height,
        chosen,
        make: Box::new(make),
    })
    .fill_all()
}

pub fn field<M>(
    value: impl Into<String>,
    hint: impl Into<String>,
    change: impl Fn(String) -> M + 'static,
) -> Element<M> {
    Element::new(Kind::Field {
        value: value.into(),
        hint: hint.into(),
        change: Rc::new(change),
        submit: None,
        is_secret: false,
    })
    .wide()
    .height(Length::Fixed(36))
    .padding(0, 11)
    .radius(8)
    .fill(Paint::Field)
    .border(Paint::Border)
}

/// Text with many lines, which the user edits. It fills its place.
pub fn editor<M>(document: &Rc<RefCell<Document>>, changed: M) -> Element<M> {
    Element::new(Kind::Editor(Rc::clone(document), changed)).fill_all()
}

pub fn slider<M>(value: f32, change: impl Fn(f32) -> M + 'static) -> Element<M> {
    let value = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    Element::new(Kind::Slider(value, Rc::new(change)))
        .wide()
        .height(Length::Fixed(24))
}

pub fn button<M>(label: impl Into<String>, message: M) -> Element<M> {
    row([text(label)])
        .along(Align::Middle)
        .height(Length::Fixed(34))
        .padding(0, 16)
        .radius(8)
        .fill(Paint::Raised)
        .border(Paint::Border)
        .on_click(message)
}

/// The button that most people want.
pub fn main_button<M>(label: impl Into<String>, message: M) -> Element<M> {
    row([title(label).paint(Paint::OnAccent)])
        .along(Align::Middle)
        .height(Length::Fixed(34))
        .padding(0, 16)
        .radius(8)
        .fill(Paint::Accent)
        .on_click(message)
}

pub fn icon_button<M>(name: &str, message: M) -> Element<M> {
    row([icon(name, 18)])
        .centered()
        .size(34, 34)
        .radius(8)
        .on_click(message)
}

/// Something that is on or off.
pub fn switch<M>(is_on: bool, message: M) -> Element<M> {
    let (side, fill, knob) = match is_on {
        true => (Align::End, Paint::Accent, Paint::OnAccent),
        false => (Align::Start, Paint::Border, Paint::Own(0xffff_ffff)),
    };
    row([space().size(16, 16).radius(8).fill(knob)])
        .along(side)
        .size(40, 22)
        .padding(0, 3)
        .radius(11)
        .fill(fill)
        .label(if is_on { "switch that is on" } else { "switch that is off" })
        .on_click(message)
}

/// A thin line between things.
pub fn line<M>() -> Element<M> {
    space().wide().height(Length::Fixed(1)).fill(Paint::Border)
}
