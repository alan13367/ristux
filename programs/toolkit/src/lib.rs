//! What windows are made of.
//!
//! A `Program` keeps what it knows, and makes a tree of elements from it with `view`. When the user
//! does something with an element, its message goes to `update`, and the tree is made again. Only
//! what looks different then is drawn, so nothing has to say what it has changed.

pub mod document;
mod element;
mod fields;
pub mod theme;
mod view;

use std::{
    env,
    error::Error,
    os::fd::{AsFd, BorrowedFd},
    time::{Duration, Instant},
};

pub use element::{
    Align, Element, Length, button, column, editor, field, icon, icon_button, icon_picture, layers,
    line, list, main_button, picture, row, scroll, slider, space, switch, text, title,
};
use fields::{Cursor, Step};
pub use ristux_drawing as drawing;
pub use ristux_drawing::text::Style;
use ristux_drawing::{geometry::Point, paint::Picture, text::Fonts};
pub use ristux_highlight as highlight;
pub use ristux_settings as settings;
use ristux_settings::{Desktop, Watcher};
pub use ristux_window as window;
use ristux_window::{
    Dropped, Event, Held, Key, LEFT_BUTTON, MIDDLE_BUTTON, Pointer, RIGHT_BUTTON, Selection, Shape,
    Things, Window, Wish, watch,
};
use theme::{Paint, Theme};
use view::{Act, Doing, Drawer, Id, Zone};

/// The numbers of keys that mean something here.
pub mod keys {
    pub const ESCAPE: u16 = 1;
    pub const F: u16 = 33;
    pub const F11: u16 = 87;
    pub const BACKSPACE: u16 = 14;
    pub const TAB: u16 = 15;
    pub const ENTER: u16 = 28;
    pub const KEYPAD_ENTER: u16 = 96;
    pub const SPACE: u16 = 57;
    pub const HOME: u16 = 102;
    pub const UP: u16 = 103;
    pub const PAGE_UP: u16 = 104;
    pub const LEFT: u16 = 105;
    pub const RIGHT: u16 = 106;
    pub const END: u16 = 107;
    pub const DOWN: u16 = 108;
    pub const PAGE_DOWN: u16 = 109;
    pub const INSERT: u16 = 110;
    pub const DELETE: u16 = 111;
    pub const F2: u16 = 60;
    pub const F5: u16 = 63;
}

/// How far a step of the wheel goes.
const WHEEL: i32 = 56;
/// How far something has to be moved before it comes along.
const FAR: i32 = 8;

pub trait Program {
    type Message: Clone;

    /// What the window shows now. The size is in units of elements, not in pixels.
    fn view(&self, size: (i32, i32)) -> Element<Self::Message>;

    fn update(&mut self, message: Self::Message, window: &mut Window);

    /// A key, before any element gets it. With `is_typing`, a field has the keyboard.
    fn key(&self, _key: &Key, _is_typing: bool) -> Option<Self::Message> {
        None
    }

    /// The user wants to close the window. Without a message, the program ends.
    fn close(&self) -> Option<Self::Message> {
        None
    }

    /// The window has the keyboard, or no longer.
    fn focus(&self, _has_focus: bool) -> Option<Self::Message> {
        None
    }

    /// The windows of others have changed.
    fn others(&self) -> Option<Self::Message> {
        None
    }

    /// The pointer has moved in the window.
    fn moved(&self) -> Option<Self::Message> {
        None
    }

    /// Whether the pointer would only be in the way.
    fn hides_pointer(&self) -> bool {
        false
    }

    /// The window has another size.
    fn resized(&mut self, _window: &mut Window) {}

    /// Files to wait for, and what to do when one can be read.
    fn files(&self) -> Vec<(BorrowedFd<'_>, Self::Message)> {
        Vec::new()
    }

    /// Something to do after some time.
    fn timer(&self) -> Option<(Duration, Self::Message)> {
        None
    }

    /// The settings of the desktop, at the start and whenever they change.
    fn settings(&mut self, _desktop: &Desktop, _window: &mut Window) {}

    fn is_over(&self) -> bool {
        false
    }
}

/// Whoever lends a program sees how it was in the end.
impl<P: Program> Program for &mut P {
    type Message = P::Message;

    fn view(&self, size: (i32, i32)) -> Element<Self::Message> {
        (**self).view(size)
    }

    fn update(&mut self, message: Self::Message, window: &mut Window) {
        (**self).update(message, window);
    }

    fn key(&self, key: &Key, is_typing: bool) -> Option<Self::Message> {
        (**self).key(key, is_typing)
    }

    fn close(&self) -> Option<Self::Message> {
        (**self).close()
    }

    fn focus(&self, has_focus: bool) -> Option<Self::Message> {
        (**self).focus(has_focus)
    }

    fn others(&self) -> Option<Self::Message> {
        (**self).others()
    }

    fn moved(&self) -> Option<Self::Message> {
        (**self).moved()
    }

    fn hides_pointer(&self) -> bool {
        (**self).hides_pointer()
    }

    fn resized(&mut self, window: &mut Window) {
        (**self).resized(window);
    }

    fn files(&self) -> Vec<(BorrowedFd<'_>, Self::Message)> {
        (**self).files()
    }

    fn timer(&self) -> Option<(Duration, Self::Message)> {
        (**self).timer()
    }

    fn settings(&mut self, desktop: &Desktop, window: &mut Window) {
        (**self).settings(desktop, window);
    }

    fn is_over(&self) -> bool {
        (**self).is_over()
    }
}

/// What the user does with elements.
struct Ui<M> {
    drawer: Drawer,
    doing: Doing,
    zones: Vec<Zone<M>>,
    /// Where the pointer is, if it is in the window.
    pointer: Option<Point>,
    /// Where in the handle of a bar the user has taken it.
    grip: i32,
    pressed_at: Point,
}

/// What a window has to do for a field.
#[derive(Debug, PartialEq)]
enum Ask {
    Copy(Selection, String),
    Paste(Selection),
}

/// What came of something that the user did.
struct Outcome<M> {
    messages: Vec<M>,
    asks: Vec<Ask>,
}

impl<M> Default for Outcome<M> {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            asks: Vec::new(),
        }
    }
}

impl<M: Clone> Ui<M> {
    fn new(theme: Theme, fonts: Fonts) -> Self {
        Self {
            drawer: Drawer::new(theme, fonts),
            doing: Doing::default(),
            zones: Vec::new(),
            pointer: None,
            grip: 0,
            pressed_at: Point::default(),
        }
    }

    /// The size of a picture in units of elements.
    fn units(&self, (width, height): (i32, i32)) -> (i32, i32) {
        let one = view::pixels(&self.drawer.theme, 1000) as f32 / 1000.0;
        ((width as f32 / one) as i32, (height as f32 / one) as i32)
    }

    fn draw(
        &mut self,
        picture: &mut Picture,
        root: &Element<M>,
        below: Option<Paint>,
    ) -> Vec<ristux_drawing::geometry::Rect> {
        self.look_for_end();
        let (damage, zones) = self.drawer.draw(picture, root, &mut self.doing, below);
        self.zones = zones;
        damage
    }

    /// Notes whether the cursor is at the end, before the elements are made again. What the user
    /// has typed since is in the old ones.
    fn look_for_end(&mut self) {
        let act = self.zone(self.doing.focus).map(|zone| &zone.act);
        self.doing.is_at_end = match act {
            Some(Act::Field { value, .. }) => self.doing.cursor == Cursor::end(value),
            _ => false,
        };
    }

    /// Finds out what is below the pointer, and says whether something looks different then.
    fn hover(&mut self) -> bool {
        let zone = self.pointer.and_then(|at| {
            let is_there = |zone: &&Zone<M>| zone.clip.contains(at) && zone.area.contains(at);
            let is_seen = |zone: &&Zone<M>| !matches!(zone.act, Act::Scroll { .. });
            self.zones.iter().rev().filter(is_there).find(is_seen)
        });
        let hovered = zone.map(|zone| zone.id);
        std::mem::replace(&mut self.doing.hovered, hovered) != hovered
    }

    fn zone(&self, id: Option<Id>) -> Option<&Zone<M>> {
        let id = id?;
        self.zones.iter().find(|zone| zone.id == id)
    }

    fn is_typing(&self) -> bool {
        let zone = self.zone(self.doing.focus);
        zone.is_some_and(|zone| matches!(zone.act, Act::Field { .. } | Act::Editor { .. }))
    }

    fn set_focus(&mut self, id: Option<Id>, is_marked: bool) {
        if self.doing.focus != id {
            let cursor = match self.zone(id).map(|zone| &zone.act) {
                Some(Act::Field { value, .. }) if is_marked => Cursor::all(value),
                Some(Act::Field { value, .. }) => Cursor::end(value),
                _ => Cursor::default(),
            };
            self.doing.cursor = cursor;
            self.doing.focus = id;
        }
        self.doing.is_marked = is_marked;
    }

    fn pointer(&mut self, pointer: Pointer, place: (f64, f64), held: Held) -> Outcome<M> {
        let mut outcome = Outcome::default();
        let at = Point::new(place.0.floor() as i32, place.1.floor() as i32);
        self.pointer = (pointer != Pointer::Leave).then_some(at);
        // Whatever is held stays below the pointer.
        self.hover();
        let hovered = self.doing.hovered;
        match pointer {
            Pointer::Move => {
                self.start_pull(at, &mut outcome);
                self.pull(at, &mut outcome);
            }
            Pointer::Leave => {}
            Pointer::Press(LEFT_BUTTON, count) => {
                self.pressed_at = at;
                self.press(at, count, held, &mut outcome);
            }
            Pointer::Press(RIGHT_BUTTON, _) => {
                // The one behind it may want it if this one does not.
                let mut zones = self.zones.iter().rev();
                let zone = zones.find(|zone| {
                    let is_there = zone.clip.contains(at) && zone.area.contains(at);
                    is_there && zone.second_click.is_some()
                });
                let place = self.units((at.x, at.y));
                let click = zone.and_then(|zone| zone.second_click.as_ref());
                outcome.messages.extend(click.map(|click| click(place)));
            }
            Pointer::Press(MIDDLE_BUTTON, _) => {
                let is_field =
                    |zone: &Zone<M>| matches!(zone.act, Act::Field { .. } | Act::Editor { .. });
                if self.zone(hovered).is_some_and(is_field) {
                    self.press(at, 1, held, &mut outcome);
                    self.doing.pressed = None;
                    outcome.asks.push(Ask::Paste(Selection::Primary));
                }
            }
            Pointer::Release(LEFT_BUTTON) => {
                let pressed = self.doing.pressed.take();
                let Some(zone) = self.zone(pressed) else {
                    return outcome;
                };
                match &zone.act {
                    Act::Button if hovered == pressed => {
                        outcome.messages.extend(zone.click.clone());
                        outcome.messages.extend(zone.release.clone());
                    }
                    Act::Field {
                        value,
                        is_secret: false,
                        ..
                    } if !self.doing.cursor.is_empty() => {
                        let marked = self.doing.cursor.within(value).marked();
                        let text = value[marked].to_string();
                        outcome.asks.push(Ask::Copy(Selection::Primary, text));
                    }
                    Act::Editor { document, .. } if document.borrow().has_marked() => {
                        let text = document.borrow().marked_text();
                        outcome.asks.push(Ask::Copy(Selection::Primary, text));
                    }
                    _ => {}
                }
            }
            Pointer::Wheel(steps) => self.wheel(at, steps, &mut outcome),
            _ => {}
        }
        outcome
    }

    fn wheel(&mut self, at: Point, steps: i32, outcome: &mut Outcome<M>) {
        let step = view::pixels(&self.drawer.theme, WHEEL);
        for zone in self.zones.iter().rev() {
            if !zone.clip.contains(at) || !zone.area.contains(at) {
                continue;
            }
            if let Some(change) = &zone.wheel {
                outcome.messages.push(change(steps));
                return;
            }
            if let Act::Editor { document, .. } = &zone.act {
                document.borrow_mut().scroll(steps as isize * 3);
                return;
            }
            if let Act::Scroll { most } = zone.act {
                let offset = self.doing.offsets.entry(zone.id).or_default();
                let new = offset.saturating_add(steps.saturating_mul(step));
                let new = new.clamp(0, most);
                // At its end, what is around it scrolls.
                if new != *offset {
                    *offset = new;
                    return;
                }
            }
        }
    }

    fn press(&mut self, at: Point, count: u32, held: Held, outcome: &mut Outcome<M>) {
        let hovered = self.doing.hovered;
        self.doing.pressed = hovered;
        let mut new_offset = None;
        let mut cursor = None;
        let Some(zone) = self.zone(hovered) else {
            self.set_focus(None, false);
            return;
        };
        match &zone.act {
            Act::Button => {
                outcome
                    .messages
                    .extend(zone.press.as_ref().map(|press| press(held, count)));
                // Buttons leave the keyboard where it is.
                self.doing.is_marked = false;
                return;
            }
            Act::Field {
                value,
                is_secret,
                line,
                start,
                ..
            } => {
                let place = view::place_at(value, line, *is_secret, (at.x - start) as f32);
                let is_same = self.doing.focus == hovered;
                cursor = Some(match count % 3 {
                    2 if !is_secret => Cursor::word(value, place),
                    0 | 2 => Cursor::all(value),
                    _ if held.shift && is_same => Cursor {
                        at: place,
                        ..self.doing.cursor
                    },
                    _ => Cursor {
                        at: place,
                        from: place,
                    },
                });
            }
            Act::Editor {
                document,
                start,
                cell,
                ..
            } => {
                let mut document = document.borrow_mut();
                let place = document.place_at(
                    (at.y - start.y).div_euclid(cell.1) as isize,
                    (at.x - start.x) as f32 / cell.0,
                );
                match count % 3 {
                    2 => document.mark_around(place, false),
                    0 => document.mark_around(place, true),
                    _ => document.go(place, held.shift),
                }
                cursor = Some(Cursor::default());
            }
            Act::Bar {
                scroll,
                most,
                handle,
            } => {
                let offset = self.doing.offsets.get(scroll).copied().unwrap_or(0);
                let room = (zone.area.height - handle).max(1);
                let top = (i64::from(room) * i64::from(offset) / i64::from(*most)) as i32;
                let place = at.y - zone.area.y;
                self.grip = match (top..top + handle).contains(&place) {
                    true => place - top,
                    false => handle / 2,
                };
                new_offset = Some(());
            }
            Act::Slider(..) | Act::Scroll { .. } => new_offset = Some(()),
        }
        if let Some(cursor) = cursor {
            self.set_focus(hovered, false);
            self.doing.cursor = cursor;
        }
        if new_offset.is_some() {
            self.pull(at, outcome);
        }
    }

    /// Something that can be pulled away has to be moved a little first.
    fn start_pull(&mut self, at: Point, outcome: &mut Outcome<M>) {
        let far = view::pixels(&self.drawer.theme, FAR);
        let by = at - self.pressed_at;
        if by.x.abs().max(by.y.abs()) < far {
            return;
        }
        let zone = self.zone(self.doing.pressed);
        if let Some(message) = zone.and_then(|zone| zone.pull.clone()) {
            // From now on, the desktop has the mouse.
            self.doing.pressed = None;
            outcome.messages.push(message);
        }
    }

    /// What takes files at a place of the window.
    fn taker(&self, place: (f64, f64)) -> Option<&Zone<M>> {
        let at = Point::new(place.0.floor() as i32, place.1.floor() as i32);
        let mut zones = self.zones.iter().rev();
        // The one behind it takes them if this one does not.
        zones.find(|it| it.files.is_some() && it.clip.contains(at) && it.area.contains(at))
    }

    fn drop_files(&mut self, dropped: Dropped) -> Outcome<M> {
        let mut outcome = Outcome::default();
        let change = self.taker(dropped.place).and_then(|it| it.files.clone());
        if let (Some(change), Things::Files(files)) = (change, dropped.things)
            && !files.is_empty()
        {
            outcome.messages.push(change((files, dropped.is_move)));
        }
        outcome
    }

    /// The pointer has moved while a button is held.
    fn pull(&mut self, at: Point, outcome: &mut Outcome<M>) {
        let Some(zone) = self.zone(self.doing.pressed) else {
            return;
        };
        match &zone.act {
            Act::Field {
                value,
                is_secret,
                line,
                start,
                ..
            } => {
                let place = view::place_at(value, line, *is_secret, (at.x - start) as f32);
                self.doing.cursor.at = place;
            }
            Act::Editor {
                document,
                start,
                cell,
                ..
            } => {
                let mut document = document.borrow_mut();
                let place = document.place_at(
                    (at.y - start.y).div_euclid(cell.1) as isize,
                    (at.x - start.x) as f32 / cell.0,
                );
                // Words that were marked with two clicks stay marked until the mouse moves.
                if at != self.pressed_at {
                    document.go(place, true);
                }
            }
            Act::Slider(value, change) => {
                let knob = view::pixels(&self.drawer.theme, 16);
                let room = (zone.area.width - knob).max(1);
                let new = (at.x - zone.area.x - knob / 2) as f32 / room as f32;
                let new = new.clamp(0.0, 1.0);
                if new != *value {
                    outcome.messages.push(change(new));
                }
            }
            Act::Bar {
                scroll,
                most,
                handle,
            } => {
                let room = i64::from((zone.area.height - handle).max(1));
                let top = i64::from(at.y - zone.area.y - self.grip).clamp(0, room);
                let offset = (top * i64::from(*most) / room) as i32;
                let scroll = *scroll;
                self.doing.offsets.insert(scroll, offset);
            }
            Act::Button | Act::Scroll { .. } => {}
        }
    }

    fn key(&mut self, key: &Key) -> Outcome<M> {
        let mut outcome = Outcome::default();
        let is_editor = |zone: &Zone<M>| matches!(zone.act, Act::Editor { .. });
        let is_text = self.zone(self.doing.focus).is_some_and(is_editor);
        if key.code == keys::TAB && !key.held.ctrl && !key.held.alt && !is_text {
            self.go_on(key.held.shift);
            return outcome;
        }
        let focus = self.doing.focus;
        let Some(zone) = self.zones.iter_mut().find(|zone| Some(zone.id) == focus) else {
            return outcome;
        };
        match &mut zone.act {
            Act::Button => {
                let is_press = [keys::ENTER, keys::KEYPAD_ENTER, keys::SPACE].contains(&key.code);
                if is_press && self.doing.is_marked && !key.is_repeated {
                    outcome.messages.extend(zone.click.clone());
                }
            }
            Act::Slider(value, change) => {
                let step = match key.code {
                    keys::LEFT | keys::DOWN => -0.05,
                    keys::RIGHT | keys::UP => 0.05,
                    _ => return outcome,
                };
                *value = (*value + step).clamp(0.0, 1.0);
                outcome.messages.push(change(*value));
            }
            Act::Field {
                value,
                change,
                submit,
                is_secret,
                ..
            } => {
                if [keys::ENTER, keys::KEYPAD_ENTER].contains(&key.code) {
                    outcome.messages.extend(submit.clone());
                    return outcome;
                }
                let before = value.clone();
                let cursor = &mut self.doing.cursor;
                *cursor = cursor.within(value);
                edit(value, cursor, key, *is_secret, &mut outcome.asks);
                if *value != before {
                    outcome.messages.push(change(value.clone()));
                }
            }
            Act::Editor {
                document, changed, ..
            } => {
                let mut wishes = Vec::new();
                if document.borrow_mut().key(key, &mut wishes) {
                    outcome.messages.push(changed.clone());
                }
                outcome
                    .asks
                    .extend(wishes.into_iter().map(|wish| match wish {
                        document::Wish::Copy(text) => Ask::Copy(Selection::Clipboard, text),
                        document::Wish::Paste => Ask::Paste(Selection::Clipboard),
                    }));
            }
            Act::Scroll { .. } | Act::Bar { .. } => {}
        }
        outcome
    }

    /// Text from the clipboard, for the field that has the keyboard.
    fn insert(&mut self, text: &str) -> Outcome<M> {
        let mut outcome = Outcome::default();
        let focus = self.doing.focus;
        let zone = self.zones.iter_mut().find(|zone| Some(zone.id) == focus);
        let act = zone.map(|zone| &mut zone.act);
        if let Some(Act::Editor {
            document, changed, ..
        }) = act
        {
            document.borrow_mut().insert(&text.replace("\r\n", "\n"));
            outcome.messages.push(changed.clone());
        } else if let Some(Act::Field { value, change, .. }) = act {
            self.doing.cursor = self.doing.cursor.within(value);
            let text = text.trim_end_matches('\n').replace('\n', " ");
            self.doing.cursor.insert(value, &text);
            outcome.messages.push(change(value.clone()));
        }
        outcome
    }

    /// What the pointer looks like where it is, or while something is pulled.
    fn shape(&self) -> Shape {
        let zone = self.zone(self.doing.pressed.or(self.doing.hovered));
        match zone.map(|zone| &zone.act) {
            Some(Act::Field { .. } | Act::Editor { .. }) => Shape::Text,
            _ => Shape::Default,
        }
    }

    /// The keyboard goes to the next element, or to the one before.
    fn go_on(&mut self, is_back: bool) {
        let zones: Vec<&Zone<M>> = self.zones.iter().filter(|it| it.takes_focus()).collect();
        if zones.is_empty() {
            return;
        }
        let now = zones.iter().position(|it| Some(it.id) == self.doing.focus);
        let next = match (now, is_back) {
            (None, false) => 0,
            (None, true) => zones.len() - 1,
            (Some(now), false) => (now + 1) % zones.len(),
            (Some(now), true) => (now + zones.len() - 1) % zones.len(),
        };
        let zone = zones[next];
        let (id, area, scroll) = (zone.id, zone.area, zone.scroll);
        // It has to be seen.
        let around = scroll.and_then(|scroll| self.zone(Some(scroll)));
        if let Some((scroll, view)) = around.map(|zone| (zone.id, zone.area)) {
            let offset = self.doing.offsets.entry(scroll).or_default();
            if area.y < view.y {
                *offset -= view.y - area.y;
            } else if area.bottom() > view.bottom() {
                *offset += area.bottom() - view.bottom();
            }
        }
        self.set_focus(Some(id), true);
    }
}

/// What a key does in a field.
fn edit(value: &mut String, cursor: &mut Cursor, key: &Key, is_secret: bool, asks: &mut Vec<Ask>) {
    let Held {
        shift, ctrl, alt, ..
    } = key.held;
    let step = match ctrl && !is_secret {
        true => Step::Word,
        false => Step::Character,
    };
    let sign = key.sign.to_ascii_lowercase();
    match key.code {
        keys::LEFT | keys::RIGHT => cursor.go(value, key.code == keys::RIGHT, step, shift),
        keys::HOME | keys::END => cursor.go(value, key.code == keys::END, Step::All, shift),
        keys::BACKSPACE => cursor.delete(value, false, step),
        keys::DELETE if !shift => cursor.delete(value, true, step),
        keys::INSERT if shift => asks.push(Ask::Paste(Selection::Clipboard)),
        _ if ctrl && !alt => match sign {
            'a' => *cursor = Cursor::all(value),
            'v' => asks.push(Ask::Paste(Selection::Clipboard)),
            'c' | 'x' if !cursor.is_empty() && !is_secret => {
                let text = value[cursor.marked()].to_string();
                asks.push(Ask::Copy(Selection::Clipboard, text));
                if sign == 'x' {
                    cursor.insert(value, "");
                }
            }
            _ => {}
        },
        _ if alt || key.held.logo => {}
        _ => {
            let typed = std::str::from_utf8(key.typed.as_bytes()).unwrap_or("");
            // Other keys send what terminals expect of them.
            if !typed.is_empty() && !typed.contains(char::is_control) {
                cursor.insert(value, typed);
            }
        }
    }
}

/// Shows a program in a window until one of them ends.
pub fn run<P: Program>(
    program: P,
    open: impl FnOnce(&Desktop) -> Result<Window, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    quietly(run_on(program, Some(Paint::Window), open))
}

fn quietly(result: Result<(), Box<dyn Error>>) -> Result<(), Box<dyn Error>> {
    match result {
        Err(error) if window::is_end(&*error) => Ok(()),
        result => result,
    }
}

/// The same for a part of the desktop, which is transparent where nothing is.
pub fn run_panel<P: Program>(
    program: P,
    open: impl FnOnce(&Desktop) -> Result<Window, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    quietly(run_on(program, None, open))
}

/// The size in pixels of something that has this size in units of elements.
pub fn pixels(desktop: &Desktop, length: i32) -> i32 {
    view::pixels(&Theme::new(desktop), length)
}

fn run_on<P: Program>(
    mut program: P,
    below: Option<Paint>,
    open: impl FnOnce(&Desktop) -> Result<Window, Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let mut desktop = Desktop::read();
    ristux_language::choose(desktop.language.as_deref());
    // Without it, changes are seen at the next start.
    let watcher = Watcher::new(&settings::path()).ok();
    let mut window = open(&desktop)?;
    let fonts = match env::var_os("RISTUX_FONTS") {
        Some(directory) => Fonts::from_directory(directory),
        None => Fonts::default(),
    };
    let mut ui = Ui::new(Theme::new(&desktop), fonts);
    ui.drawer.choose_fonts(&desktop);
    program.settings(&desktop, &mut window);
    let mut is_dirty = true;
    let mut due: Option<Instant> = None;
    while !program.is_over() {
        while let Some(event) = window.next_event() {
            // The elements have to be where they are when something happens with them.
            let has_new_place = matches!(event, Event::Resized);
            let outcome = match event {
                Event::Resized => {
                    program.resized(&mut window);
                    Outcome::default()
                }
                Event::Close => match program.close() {
                    Some(message) => Outcome {
                        messages: vec![message],
                        ..Outcome::default()
                    },
                    None => return Ok(()),
                },
                Event::Focus(has_focus) => Outcome {
                    messages: program.focus(has_focus).into_iter().collect(),
                    ..Outcome::default()
                },
                Event::Key(key) => match program.key(&key, ui.is_typing()) {
                    Some(message) => Outcome {
                        messages: vec![message],
                        ..Outcome::default()
                    },
                    None => ui.key(&key),
                },
                Event::Pointer(pointer, place, held) => {
                    let steps = |steps: i32| match desktop.has_natural_scrolling {
                        true => -steps,
                        false => steps,
                    };
                    let pointer = match pointer {
                        Pointer::Wheel(count) => Pointer::Wheel(steps(count)),
                        pointer => pointer,
                    };
                    let hovered = ui.doing.hovered;
                    let mut outcome = ui.pointer(pointer, place, held);
                    if pointer == Pointer::Move {
                        outcome.messages.extend(program.moved());
                    }
                    let is_quiet = matches!(pointer, Pointer::Move | Pointer::Leave)
                        && ui.doing.hovered == hovered
                        && ui.doing.pressed.is_none()
                        && outcome.messages.is_empty();
                    if is_quiet {
                        continue;
                    }
                    outcome
                }
                Event::Pasted(bytes) => ui.insert(&String::from_utf8_lossy(&bytes)),
                Event::Above(place, has_files) => {
                    let taker = ui.taker(place).filter(|_| has_files).map(|it| it.id);
                    window.wish(match taker {
                        Some(_) => Wish::Move,
                        None => Wish::Nothing,
                    });
                    if std::mem::replace(&mut ui.doing.taker, taker) == taker {
                        continue;
                    }
                    Outcome::default()
                }
                Event::Gone => {
                    ui.doing.taker = None;
                    Outcome::default()
                }
                Event::Dropped(dropped) => ui.drop_files(dropped),
                Event::Replaced => Outcome::default(),
                Event::Asked(number) => {
                    let root = program.view(ui.units(window.size()));
                    let size = window.size();
                    let description = ui.drawer.describe(size, &root, &mut ui.doing);
                    window.describe(number, &description)?;
                    continue;
                }
                Event::Others => Outcome {
                    messages: program.others().into_iter().collect(),
                    ..Outcome::default()
                },
            };
            is_dirty = true;
            for ask in outcome.asks {
                match ask {
                    Ask::Copy(selection, text) => window.copy(selection, &text),
                    Ask::Paste(selection) => window.paste(selection)?,
                }
            }
            let is_new = has_new_place || !outcome.messages.is_empty();
            for message in outcome.messages {
                program.update(message, &mut window);
            }
            if is_new && !program.is_over() {
                // Nothing is drawn yet, but the next event already finds the new elements.
                let root = program.view(ui.units(window.size()));
                ui.look_for_end();
                ui.zones = ui.drawer.lay_out(window.size(), &root, &mut ui.doing);
            }
        }
        if program.is_over() {
            break;
        }
        if is_dirty && window.can_show() {
            let size = ui.units(window.size());
            // What is below the pointer may be something else now, which looks different then.
            let mut changes = Vec::new();
            for _ in 0..2 {
                let root = program.view(size);
                changes.extend(ui.draw(window.picture(), &root, below));
                if !ui.hover() {
                    break;
                }
            }
            window.show(&changes)?;
            window.set_shape(ui.shape());
            window.hide_pointer(program.hides_pointer());
            is_dirty = false;
        }

        let timer = program.timer();
        let now = Instant::now();
        if timer.is_none() {
            due = None;
        }
        let timeout = timer.as_ref().map(|(after, _)| {
            // A program that wants it earlier than before gets it earlier.
            let next = due.map_or(now + *after, |due| due.min(now + *after));
            due = Some(next);
            let due = next;
            due.saturating_duration_since(now)
        });
        let files = program.files();
        let mut watches: Vec<_> = files.iter().map(|(file, _)| watch(*file, false)).collect();
        watches.extend(watcher.iter().map(|it| watch(it.as_fd(), false)));
        window.wait(&mut watches, timeout)?;
        let ready: Vec<bool> = watches.iter().map(|it| it.is_ready).collect();
        drop(watches);
        let mut messages: Vec<P::Message> = files
            .into_iter()
            .zip(&ready)
            .filter(|(_, is_ready)| **is_ready)
            .map(|((_, message), _)| message)
            .collect();
        if due.is_some_and(|due| due <= Instant::now()) {
            messages.extend(timer.map(|(_, message)| message));
            due = None;
        }
        for message in messages {
            program.update(message, &mut window);
            is_dirty = true;
        }
        if let Some(watcher) = watcher.as_ref().filter(|_| ready.last() == Some(&true)) {
            watcher.clear();
            let new = Desktop::read();
            ristux_language::choose(new.language.as_deref());
            if new != desktop {
                desktop = new;
                ui.drawer.theme = Theme::new(&desktop);
                ui.drawer.choose_fonts(&desktop);
                program.settings(&desktop, &mut window);
                is_dirty = true;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ristux_drawing::geometry::Rect;

    #[derive(Clone, Debug, PartialEq)]
    enum Message {
        Click(usize),
        Second,
        Text(String),
        Done,
        Value(f32),
    }

    const SIZE: (i32, i32) = (200, 100);

    fn at(x: i32, y: i32) -> (f64, f64) {
        (f64::from(x), f64::from(y))
    }

    struct Bench(Ui<Message>, Picture);

    impl Bench {
        fn new() -> Self {
            let directory = env::var_os("FONTS").unwrap_or_default();
            let ui = Ui::new(Theme::default(), Fonts::from_directory(directory));
            Self(ui, Picture::new(SIZE.0, SIZE.1))
        }

        fn draw(&mut self, root: &Element<Message>) -> Vec<Rect> {
            self.0.draw(&mut self.1, root, Some(Paint::Window))
        }

        fn point(&mut self, pointer: Pointer, x: i32, y: i32) -> Vec<Message> {
            let outcome = self.0.pointer(pointer, at(x, y), Held::default());
            outcome.messages
        }

        fn click(&mut self, x: i32, y: i32) -> Vec<Message> {
            assert_eq!(self.point(Pointer::Press(LEFT_BUTTON, 1), x, y), []);
            self.point(Pointer::Release(LEFT_BUTTON), x, y)
        }

        fn type_key(&mut self, code: u16, shift: bool) -> Vec<Message> {
            let held = Held {
                shift,
                ..Held::default()
            };
            let key = Key {
                code,
                sign: ' ',
                typed: Default::default(),
                held,
                is_repeated: false,
            };
            self.0.key(&key).messages
        }
    }

    fn block(number: usize) -> Element<Message> {
        space().size(20, 20).on_click(Message::Click(number))
    }

    #[test]
    fn long_text_is_edited() {
        let mut bench = Bench::new();
        let document = document::Document::new("one\ntwo\nthree");
        let document = std::rc::Rc::new(std::cell::RefCell::new(document));
        let root = editor(&document, Message::Done);
        bench.draw(&root);
        assert_eq!(bench.point(Pointer::Press(LEFT_BUTTON, 1), 150, 30), []);
        assert!(bench.0.is_typing());
        assert_eq!(document.borrow().cursor(), document::Place::new(1, 3));
        // Far below the text is its end.
        bench.point(Pointer::Move, 150, 95);
        assert_eq!(document.borrow().marked_text(), "\nthree");
        let outcome = bench
            .0
            .pointer(Pointer::Release(LEFT_BUTTON), at(150, 95), Held::default());
        assert_eq!(
            outcome.asks,
            [Ask::Copy(Selection::Primary, "\nthree".into())]
        );
        assert_eq!(bench.type_key(keys::BACKSPACE, false), [Message::Done]);
        assert_eq!(bench.type_key(keys::TAB, false), [Message::Done]);
        assert_eq!(bench.0.insert("a\r\nb").messages, [Message::Done]);
        assert_eq!(document.borrow().text(), "one\ntwo a\nb");
        assert_eq!(bench.type_key(keys::UP, false), []);
        bench.point(Pointer::Press(LEFT_BUTTON, 2), 60, 10);
        bench.point(Pointer::Release(LEFT_BUTTON), 60, 10);
        assert_eq!(document.borrow().marked_text(), "one");
        bench.draw(&root);
        // Nothing has changed, so nothing is drawn.
        assert_eq!(bench.draw(&root), []);
    }

    #[test]
    fn elements_share_the_room() {
        let mut bench = Bench::new();
        let fill = space().fill_all().on_click(Message::Click(9));
        let tree = row([block(1), fill, block(2)]).gap(10).fill_all();
        bench.draw(&tree);
        let areas: Vec<Rect> = bench.0.zones.iter().map(|zone| zone.area).collect();
        let expected = [
            Rect::new(0, 40, 20, 20),
            Rect::new(30, 0, 140, 100),
            Rect::new(180, 40, 20, 20),
        ];
        assert_eq!(areas, expected);
        assert_eq!(bench.click(185, 45), [Message::Click(2)]);
        assert_eq!(bench.click(185, 5), []);
        let tree = column([block(1), block(2)])
            .along(Align::End)
            .across(Align::Middle)
            .padding(5, 0)
            .fill_all();
        bench.draw(&tree);
        assert_eq!(bench.0.zones[1].area, Rect::new(90, 75, 20, 20));
    }

    #[test]
    fn only_changes_are_drawn() {
        let mut bench = Bench::new();
        let tree = |paint| {
            let colored = space().size(20, 20).fill(paint);
            row([block(1), colored, block(2)]).fill_all()
        };
        assert_eq!(bench.draw(&tree(Paint::Accent)).len(), 1);
        assert!(bench.draw(&tree(Paint::Accent)).is_empty());
        let damage = bench.draw(&tree(Paint::Danger));
        assert_eq!(damage, [Rect::new(20, 40, 20, 20)]);
        // The same as if all of it were new.
        let mut other = Bench::new();
        other.draw(&tree(Paint::Danger));
        assert!(bench.1.pixels == other.1.pixels);
        // The pointer changes what it is on.
        bench.point(Pointer::Move, 5, 45);
        let damage = bench.draw(&tree(Paint::Danger));
        assert_eq!(damage, [Rect::new(0, 40, 20, 20)]);
        bench.point(Pointer::Leave, 0, 0);
        bench.draw(&tree(Paint::Danger));
        assert!(bench.1.pixels == other.1.pixels);
    }

    #[test]
    fn a_click_can_be_taken_back() {
        let mut bench = Bench::new();
        let block = block(1).on_second_click(|_| Message::Second);
        let press = |_, count| match count {
            2 => Message::Done,
            _ => Message::Second,
        };
        bench.draw(&block.on_press(press));
        let first = bench.point(Pointer::Press(LEFT_BUTTON, 1), 5, 5);
        assert_eq!(first, [Message::Second]);
        assert_eq!(bench.point(Pointer::Release(LEFT_BUTTON), 205, 5), []);
        let second = bench.point(Pointer::Press(RIGHT_BUTTON, 1), 5, 5);
        assert_eq!(second, [Message::Second]);
        let double = bench.point(Pointer::Press(LEFT_BUTTON, 2), 5, 5);
        assert_eq!(double, [Message::Done]);
        let off = Bench::new();
        let mut off = off;
        off.draw(&row([super::tests::block(1)]).off(true));
        assert!(off.0.zones.is_empty());
    }

    #[test]
    fn long_lists_make_only_what_is_seen() {
        let made = std::rc::Rc::new(std::cell::Cell::new(0));
        let tree = |chosen| {
            let made = made.clone();
            list(100_000, 20, chosen, move |number| {
                made.set(made.get() + 1);
                space().fill_all().on_click(Message::Click(number))
            })
        };
        let mut bench = Bench::new();
        bench.draw(&tree(None));
        assert_eq!(made.get(), 5);
        assert_eq!(bench.click(5, 45), [Message::Click(2)]);
        bench.point(Pointer::Wheel(1), 5, 45);
        bench.draw(&tree(None));
        assert_eq!(bench.click(5, 45), [Message::Click(5)]);
        bench.draw(&tree(Some(99_999)));
        assert_eq!(bench.click(5, 99), [Message::Click(99_999)]);
        // The user can still go elsewhere.
        bench.point(Pointer::Wheel(-1), 5, 45);
        bench.draw(&tree(Some(99_999)));
        assert_eq!(bench.click(5, 99), [Message::Click(99_997)]);
        // The bar goes to the start.
        bench.point(Pointer::Press(LEFT_BUTTON, 1), 195, 99);
        bench.point(Pointer::Move, 195, -500);
        bench.point(Pointer::Release(LEFT_BUTTON), 195, -500);
        bench.draw(&tree(Some(99_999)));
        assert_eq!(bench.click(5, 5), [Message::Click(0)]);
    }

    #[test]
    fn the_keyboard_goes_through_elements() {
        let mut bench = Bench::new();
        let tree = || {
            let rows = (0..10).map(block);
            let slider = slider(0.5, Message::Value);
            scroll(column(rows.chain([slider])))
        };
        bench.draw(&tree());
        for _ in 0..3 {
            bench.type_key(keys::TAB, false);
        }
        assert_eq!(bench.type_key(keys::ENTER, false), [Message::Click(2)]);
        bench.type_key(keys::TAB, true);
        assert_eq!(bench.type_key(keys::SPACE, false), [Message::Click(1)]);
        bench.type_key(keys::TAB, true);
        bench.type_key(keys::TAB, true);
        assert_eq!(bench.type_key(keys::RIGHT, false), [Message::Value(0.55)]);
        // It has scrolled to the slider.
        bench.draw(&tree());
        let focus = bench.0.doing.focus;
        let area = bench.0.zone(focus).unwrap().area;
        assert_eq!(area.bottom(), 100);
    }

    #[test]
    fn sliders_follow_the_pointer() {
        let mut bench = Bench::new();
        let tree = slider(0.0, Message::Value);
        bench.draw(&column([tree]).fill_all());
        let pressed = bench.point(Pointer::Press(LEFT_BUTTON, 1), 100, 10);
        assert_eq!(pressed, [Message::Value(0.5)]);
        let moved = bench.point(Pointer::Move, 900, 10);
        assert_eq!(moved, [Message::Value(1.0)]);
    }

    #[test]
    fn fields_are_edited() {
        if env::var_os("FONTS").is_none() {
            return;
        }
        let mut bench = Bench::new();
        let tree = |text: &str| {
            let field = field(text, "Search", Message::Text);
            column([field.submit(Message::Done).focused()]).fill_all()
        };
        bench.draw(&tree("one two"));
        assert!(bench.0.is_typing());
        assert_eq!(
            bench.0.insert("!\n").messages,
            [Message::Text("one two!".into())]
        );
        bench.draw(&tree("one two!"));
        let message = bench.type_key(keys::BACKSPACE, false);
        assert_eq!(message, [Message::Text("one two".into())]);
        // Two keys may come before the program shows the first one.
        let message = bench.type_key(keys::BACKSPACE, false);
        assert_eq!(message, [Message::Text("one tw".into())]);
        assert_eq!(bench.type_key(keys::ENTER, false), [Message::Done]);
        bench.draw(&tree("one tw"));
        // A click before the first character, and one that marks to the end.
        bench.point(Pointer::Press(LEFT_BUTTON, 1), 3, 18);
        bench.point(Pointer::Move, 190, 18);
        let outcome = bench
            .0
            .pointer(Pointer::Release(LEFT_BUTTON), at(190, 18), Held::default());
        assert_eq!(
            outcome.asks,
            [Ask::Copy(Selection::Primary, "one tw".into())]
        );
        let message = bench.type_key(keys::DELETE, false);
        assert_eq!(message, [Message::Text(String::new())]);
        // A cursor at the end stays there when the program adds something, and another one does not.
        bench.draw(&tree(""));
        bench.draw(&tree("7 * "));
        let message = bench.0.insert("6").messages;
        assert_eq!(message, [Message::Text("7 * 6".into())]);
        bench.draw(&tree("7 * 6"));
        bench.type_key(keys::HOME, false);
        bench.draw(&tree("7 * 6 + 1"));
        let message = bench.0.insert("2").messages;
        assert_eq!(message, [Message::Text("27 * 6 + 1".into())]);
    }

    #[test]
    fn elements_say_what_they_are() {
        if env::var_os("FONTS").is_none() {
            return;
        }
        let mut bench = Bench::new();
        let click = || Message::Click(1);
        let icons = row([icon("save", 10)]).on_click(click());
        let chosen = row([text("Light")]).fill(Paint::Chosen).on_click(click());
        let checked = row([text("Blue"), icon("check", 10)]).on_click(click());
        let hidden = field("hunter2", "Password", Message::Text).secret();
        let typed = field("a", "Name", Message::Text);
        let named = row([icon("x", 10)]).label("Close it").on_click(click());
        let root = column([icons, chosen, checked, named, hidden, typed, switch(true, click())]);
        let words = bench.0.drawer.describe((200, 400), &root.fill_all(), &mut bench.0.doing);
        let said: Vec<&str> = words
            .as_str()
            .lines()
            .filter_map(|line| line.splitn(5, ' ').nth(4))
            .collect();
        let expected = [
            "button \"save\"",
            "button \"Light\" chosen",
            "button \"Blue\" chosen",
            "button \"Close it\"",
            "secret \"\"",
            "field \"a\"",
            "button \"switch that is on\"",
        ];
        assert_eq!(said, expected);
        assert!(!words.as_str().contains("hunter2"));
    }

    #[test]
    fn text_is_wrapped() {
        if env::var_os("FONTS").is_none() {
            return;
        }
        let mut bench = Bench::new();
        let long = "Some words that are longer than a line, and averyveryveryveryverylongword";
        bench.draw(&column([text(long).wrapped(), block(1)]).fill_all());
        let area = bench.0.zones[0].area;
        assert!(area.y >= 60 && area.y % 20 == 0, "{area:?}");
        bench.draw(&column([text(long), block(1)]).fill_all());
        assert_eq!(bench.0.zones[0].area.y, 20);
    }
}
