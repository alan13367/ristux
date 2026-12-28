//! Who gets the keys and the mouse, and what the desktop does with them itself: `wl_seat`.

use std::{fs::File, os::fd::AsFd, rc::Rc, time::Instant};

use wayland_protocols::wp::cursor_shape::v1::server::{
    wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::{self, WpCursorShapeManagerV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId,
    protocol::{
        wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
        wl_pointer::{self, Axis, AxisSource, ButtonState, WlPointer},
        wl_seat::{self, Capability, WlSeat},
        wl_surface::WlSurface,
        wl_touch::{self, WlTouch},
    },
};

use ristux_keyboard::Layout;

use crate::{
    desktop::Desktop,
    devices::Input,
    geometry::{Point, Rect},
    keymap,
    paint::Picture,
    pull::Pulled,
    shell::Size,
    surfaces::{Key, Role, key_of},
    theme::{self, Button, Shape},
};

pub const LEFT: u16 = 0x110;
const RIGHT: u16 = 0x111;
/// How far a large window has to be pulled before it comes off.
const PULL: i32 = 8;
/// How wide the invisible border is that changes the size of a window.
const BORDER: i32 = 6;
/// Pixels for one step of the wheel.
const STEP: f64 = 15.0;
/// Two clicks within this time are a double one.
const DOUBLE_CLICK_MILLIS: u32 = 400;

const TOP: u32 = 1;
const BOTTOM: u32 = 2;
const ON_LEFT: u32 = 4;
const ON_RIGHT: u32 = 8;

pub const KEY_ESCAPE: u16 = 1;

pub const SHIFT: u32 = 1;
const CAPS: u32 = 2;
pub const CTRL: u32 = 4;
pub const ALT: u32 = 8;
const NUM: u32 = 16;
pub const SUPER: u32 = 64;
pub const ALT_GR: u32 = 128;

/// What is below the pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    Nothing,
    /// A surface, and where it starts on the screen.
    Surface(Key, Point),
    Title(Key),
    Button(Key, Button),
    /// The border of a window, with its sides.
    Border(Key, u32),
}

/// What the user pulls.
#[derive(Clone, Copy, Debug, Default)]
enum Drag {
    #[default]
    None,
    Move {
        key: Key,
        /// Where in the window it was taken.
        at: Point,
        /// Where the window was before.
        start: Point,
    },
    /// A window that is as large as the screen, or half of it, before it comes off, and where the
    /// pointer was.
    Pull(Key, Point),
    Resize {
        key: Key,
        sides: u32,
        from: Point,
        size: (i32, i32),
    },
}

pub enum Cursor {
    /// One of the desktop's own.
    Shape(Shape),
    Hidden,
    /// A surface, and its pixel that points.
    Surface(Key, Point),
}

pub struct Pointer {
    /// Fractions add up when the mouse is slow.
    x: f64,
    y: f64,
    resources: Vec<WlPointer>,
    /// The surface that gets what happens, and where it starts.
    focus: Option<(Key, Point)>,
    enter_serial: u32,
    pub target: Target,
    held: Vec<u16>,
    drag: Drag,
    /// What comes from another window, or from this one.
    pub pulled: Option<Pulled>,
    /// The button of a window that was pressed.
    pressed: Option<(Key, Button)>,
    last_title_click: Option<(Key, u32)>,
    pub cursor: Cursor,
    /// All that the desktop has, in their order, with the pixels that point.
    shapes: Vec<(Rc<Picture>, Point)>,
}

pub struct Keyboard {
    /// What the keys type, and how long this is.
    keymap: Option<(File, u32)>,
    layout: String,
    resources: Vec<WlKeyboard>,
    focus: Option<Key>,
    held: Vec<u16>,
    /// Those that the desktop used itself, so programs do not hear about their release either.
    used: Vec<u16>,
    locked: u32,
    sent: (u32, u32),
    /// Nothing else happened since this key was pressed. So Super opens the launcher, and others
    /// may stay for the next key.
    alone: Option<u16>,
    /// Those that count for the next key, and those that count until they are pressed again.
    waiting: u32,
    kept: u32,
}

impl Pointer {
    /// On a smaller screen it could be outside.
    pub fn keep_within(&mut self, size: (i32, i32)) {
        self.x = self.x.clamp(0.0, f64::from(size.0 - 1));
        self.y = self.y.clamp(0.0, f64::from(size.1 - 1));
    }

    pub fn new(size: (i32, i32)) -> Self {
        let mut pointer = Self {
            x: f64::from(size.0) / 2.0,
            y: f64::from(size.1) / 2.0,
            resources: Vec::new(),
            focus: None,
            enter_serial: 0,
            target: Target::Nothing,
            held: Vec::new(),
            drag: Drag::None,
            pulled: None,
            pressed: None,
            last_title_click: None,
            cursor: Cursor::Shape(Shape::Arrow),
            shapes: Vec::new(),
        };
        pointer.draw_shapes(100);
        pointer
    }

    /// Draws all shapes for a size in per cent.
    pub fn draw_shapes(&mut self, size: i32) {
        let shapes = Shape::ALL.iter().map(|shape| {
            let (picture, (x, y)) = theme::pointer(*shape, size as f32 / 100.0);
            (picture, Point::new(x, y))
        });
        self.shapes = shapes.collect();
    }

    pub fn place(&self) -> Point {
        Point::new(self.x as i32, self.y as i32)
    }

    /// The shape that shows what the desktop itself would do here, or what a program wants.
    pub fn shape(&self) -> Option<Shape> {
        let of_sides = |sides: u32| match sides {
            ON_LEFT | ON_RIGHT => Shape::LeftRight,
            TOP | BOTTOM => Shape::UpDown,
            it if it == TOP | ON_LEFT || it == BOTTOM | ON_RIGHT => Shape::Falling,
            it if it == TOP | ON_RIGHT || it == BOTTOM | ON_LEFT => Shape::Rising,
            _ => Shape::Arrow,
        };
        if let Some(pulled) = &self.pulled {
            let is_wanted = pulled.is_wanted();
            return Some(if is_wanted { Shape::Hand } else { Shape::Not });
        }
        match (self.drag, self.target, &self.cursor) {
            (Drag::Resize { sides, .. }, ..) => Some(of_sides(sides)),
            (Drag::Move { .. } | Drag::Pull(..), ..) => Some(Shape::Arrow),
            (_, Target::Border(_, sides), _) => Some(of_sides(sides)),
            (_, _, Cursor::Shape(shape)) => Some(*shape),
            _ => None,
        }
    }

    pub fn picture(&self, shape: Shape) -> &(Rc<Picture>, Point) {
        &self.shapes[shape as usize]
    }

    /// Whether a button is held that was pressed in a surface like this.
    pub fn is_held_in(&self, is_it: impl Fn(Key) -> bool) -> bool {
        let is_free = matches!(self.drag, Drag::None) && self.pulled.is_none();
        is_free && !self.held.is_empty() && self.focus.is_some_and(|(key, _)| is_it(key))
    }

    pub fn within(&self, origin: Point) -> (f64, f64) {
        (self.x - f64::from(origin.x), self.y - f64::from(origin.y))
    }
}

fn modifier(code: u16) -> u32 {
    match code {
        42 | 54 => SHIFT,
        29 | 97 => CTRL,
        56 => ALT,
        100 => ALT_GR,
        125 | 126 => SUPER,
        _ => 0,
    }
}

impl Keyboard {
    pub fn new() -> Self {
        Self {
            keymap: None,
            layout: String::new(),
            resources: Vec::new(),
            focus: None,
            held: Vec::new(),
            used: Vec::new(),
            // As on the consoles.
            locked: NUM,
            sent: (0, NUM),
            alone: None,
            waiting: 0,
            kept: 0,
        }
    }

    /// Tells a program what the keys type.
    fn describe_to(&self, keyboard: &WlKeyboard) {
        if let Some((file, len)) = &self.keymap {
            keyboard.keymap(KeymapFormat::XkbV1, file.as_fd(), *len);
        }
    }

    pub fn pressed(&self) -> u32 {
        let held = self.held.iter().fold(0, |all, code| all | modifier(*code));
        held | self.waiting | self.kept
    }

    pub fn layout(&self) -> &str {
        &self.layout
    }

    /// A key like Shift was pressed alone: it waits for the next key, then stays, and then goes.
    fn stick(&mut self, modifier: u32) {
        if self.kept & modifier != 0 {
            self.kept &= !modifier;
        } else if self.waiting & modifier != 0 {
            self.waiting &= !modifier;
            self.kept |= modifier;
        } else {
            self.waiting |= modifier;
        }
    }
}

/// The objects of the program that a surface belongs to.
fn of_same_client<'a, T: Resource + 'a>(
    all: &'a [T],
    surface: &impl Resource,
) -> impl Iterator<Item = &'a T> {
    let id = surface.id();
    all.iter()
        .filter(move |resource| resource.id().same_client_as(&id))
}

impl Desktop {
    /// Takes the layout and how keys repeat from the settings, and tells all programs.
    pub fn apply_keyboard_settings(&mut self) {
        let wanted = self.settings.keyboard_layout.clone();
        let is_known = |name: &String| Layout::from_name(name).is_some();
        let layout = wanted.filter(is_known).unwrap_or_else(keymap::current);
        if layout != self.keyboard.layout {
            self.keyboard.keymap = keymap::share(&keymap::describe(&layout)).ok();
            self.keyboard.layout = layout;
            for keyboard in &self.keyboard.resources {
                self.keyboard.describe_to(keyboard);
            }
        }
        for keyboard in &self.keyboard.resources {
            self.tell_repeat(keyboard);
        }
        if !self.settings.has_sticky_keys {
            (self.keyboard.waiting, self.keyboard.kept) = (0, 0);
            self.tell_modifiers();
        }
    }

    fn tell_repeat(&self, keyboard: &WlKeyboard) {
        if keyboard.version() >= 4 {
            keyboard.repeat_info(self.settings.repeat_rate, self.settings.repeat_delay);
        }
    }

    /// Nobody gets anything from the keyboard and the mouse any more, whatever is held.
    pub fn stop_input(&mut self) {
        self.cancel_pull();
        self.pointer.drag = Drag::None;
        self.pointer.pressed = None;
        self.pointer.target = Target::Nothing;
        self.focus_pointer(None);
        self.focus_keyboard(None);
    }

    /// What a mouse says, the way the user wants it.
    pub fn adjusted(&self, input: Input) -> Input {
        match input {
            Input::Move(x, y) => {
                let speed = f64::from(self.settings.pointer_speed) / 100.0;
                Input::Move(x * speed, y * speed)
            }
            Input::Button(LEFT, is_pressed) if self.settings.is_left_handed => {
                Input::Button(RIGHT, is_pressed)
            }
            Input::Button(RIGHT, is_pressed) if self.settings.is_left_handed => {
                Input::Button(LEFT, is_pressed)
            }
            input => input,
        }
    }

    pub fn input(&mut self, time: u32, input: Input) {
        self.last_input = Instant::now();
        match input {
            Input::Move(x, y) => {
                self.move_pointer(time, self.pointer.x + x, self.pointer.y + y);
            }
            Input::Place(x, y) => {
                let (width, height) = self.size;
                self.move_pointer(time, x * f64::from(width - 1), y * f64::from(height - 1));
            }
            Input::Button(code, is_pressed) => self.button(time, code, is_pressed),
            Input::Wheel(x, y) => self.wheel(time, x, y),
            Input::Key(code, is_pressed) => self.key(time, code, is_pressed),
        }
    }

    /// A key that was pressed for the desktop itself, so programs hear nothing of it.
    pub fn use_key(&mut self, code: u16) {
        self.keyboard.alone = None;
        self.keyboard.held.push(code);
        self.keyboard.used.push(code);
    }

    // The mouse

    fn move_pointer(&mut self, time: u32, x: f64, y: f64) {
        let before = self.pointer.place();
        self.pointer.x = x.clamp(0.0, f64::from(self.size.0 - 1));
        self.pointer.y = y.clamp(0.0, f64::from(self.size.1 - 1));
        let place = self.pointer.place();
        self.wants_frame |= place != before;
        if self.pointer.pulled.is_some() {
            self.pull_on(time);
            return;
        }
        if let Drag::Pull(key, from) = self.pointer.drag {
            self.pull_off(key, from);
        }
        match self.pointer.drag {
            Drag::Pull(..) => return,
            Drag::Move { key, at, .. } => {
                // The title stays where it can be taken again.
                let work = self.work;
                let mut new = place - at;
                new.y = new.y.clamp(work.y, work.bottom() - 1);
                if let Some(shell) = self.shells.get_mut(&key) {
                    shell.place = new;
                }
                return;
            }
            Drag::Resize {
                key,
                sides,
                from,
                size,
            } => {
                let by = place - from;
                let grow = |side: u32, opposite: u32, by: i32| match () {
                    () if sides & side != 0 => by,
                    () if sides & opposite != 0 => -by,
                    () => 0,
                };
                let size = (
                    size.0 + grow(ON_RIGHT, ON_LEFT, by.x),
                    size.1 + grow(BOTTOM, TOP, by.y),
                );
                self.resize(key, size);
                return;
            }
            Drag::None => {}
        }
        self.look_below_pointer();
        let Some((key, origin)) = self.pointer.focus else {
            return;
        };
        let (x, y) = self.pointer.within(origin);
        self.tell_pointers(key, |pointer| pointer.motion(time, x, y));
    }

    /// Sends something to the program of a surface, as one step.
    fn tell_pointers(&self, key: Key, tell: impl Fn(&WlPointer)) {
        let Some(surface) = self.surfaces.get(&key) else {
            return;
        };
        for pointer in of_same_client(&self.pointer.resources, &surface.resource) {
            tell(pointer);
            if pointer.version() >= 5 {
                pointer.frame();
            }
        }
    }

    pub fn target_at(&self, at: Point) -> Target {
        for key in self.popups.iter().rev().filter(|_| !self.is_locked) {
            if let Some((key, origin)) = self.part_at(*key, self.origin(*key), at) {
                return Target::Surface(key, origin);
            }
        }
        for key in self.order().into_iter().rev() {
            let Some(window) = self.window(key) else {
                // A panel
                if let Some((key, origin)) = self.part_at(key, self.origin(key), at) {
                    return Target::Surface(key, origin);
                }
                continue;
            };
            let area = self.area(key);
            let title = window.title_height();
            let whole = Rect::new(area.x, area.y - title, area.width, area.height + title);
            if title > 0 && at.y < area.y && whole.contains(at) {
                // The uppermost pixels change the size.
                if window.size == Size::Normal && at.y < whole.y + 3 {
                    return Target::Border(key, TOP);
                }
                return match self.sizes.button_at(at.x - area.x, area.width) {
                    Some(button) => Target::Button(key, button),
                    None => Target::Title(key),
                };
            }
            if let Some((key, origin)) = self.part_at(key, self.origin(key), at) {
                return Target::Surface(key, origin);
            }
            // Programs that draw their frame look after its border, too.
            let border = Rect::new(
                whole.x - BORDER,
                whole.y - BORDER,
                whole.width + 2 * BORDER,
                whole.height + 2 * BORDER,
            );
            if title > 0 && window.size == Size::Normal && border.contains(at) {
                // The corners are larger than the border is wide.
                let corner = 2 * BORDER;
                let mut sides = 0;
                sides |= if at.x < whole.x + corner { ON_LEFT } else { 0 };
                sides |= if at.x >= whole.right() - corner {
                    ON_RIGHT
                } else {
                    0
                };
                sides |= if at.y < whole.y + corner { TOP } else { 0 };
                sides |= if at.y >= whole.bottom() - corner {
                    BOTTOM
                } else {
                    0
                };
                return Target::Border(key, sides);
            }
        }
        Target::Nothing
    }

    /// Finds out what is below the pointer. Also needed when windows change and the pointer does
    /// not.
    pub fn look_below_pointer(&mut self) {
        // While a button is held, everything goes to where it was pressed.
        if !self.pointer.held.is_empty() {
            return;
        }
        let target = self.target_at(self.pointer.place());
        self.wants_frame |= target != self.pointer.target
            && [target, self.pointer.target]
                .iter()
                .any(|it| matches!(it, Target::Button(..) | Target::Border(..)));
        self.pointer.target = target;
        let focus = match target {
            Target::Surface(key, origin) => Some((key, origin)),
            _ => None,
        };
        let was_in = self.pointer.focus.map(|(key, _)| key);
        self.focus_pointer(focus);
        let is_new = focus.map(|(key, _)| key) != was_in;
        if is_new && self.settings.focus_follows_pointer {
            self.focus_below_pointer();
        }
    }

    /// Gives the keys to the window below the pointer, which stays where it is among the others.
    fn focus_below_pointer(&mut self) {
        let Some((key, _)) = self.pointer.focus.filter(|_| !self.is_locked) else {
            return;
        };
        let window = self.shell_of(key).and_then(|key| self.window_of(key));
        if window.is_some() && window != self.keyboard_window() && self.popups.is_empty() {
            self.focus_keyboard(window);
            self.wants_frame = true;
        }
    }

    pub fn focus_pointer(&mut self, focus: Option<(Key, Point)>) {
        let before = self.pointer.focus;
        if before.map(|(key, _)| key) == focus.map(|(key, _)| key) {
            // It may have moved below the pointer.
            self.pointer.focus = focus;
            return;
        }
        let serial = self.new_serial();
        if let Some((key, _)) = before
            && let Some(surface) = self.surfaces.get(&key)
        {
            self.tell_pointers(key, |pointer| pointer.leave(serial, &surface.resource));
        }
        self.pointer.focus = focus;
        self.pointer.enter_serial = serial;
        self.pointer.cursor = Cursor::Shape(Shape::Arrow);
        self.wants_frame = true;
        if let Some((key, origin)) = focus
            && let Some(surface) = self.surfaces.get(&key)
        {
            let (x, y) = self.pointer.within(origin);
            self.tell_pointers(key, |pointer| {
                pointer.enter(serial, &surface.resource, x, y)
            });
        }
    }

    fn button(&mut self, time: u32, code: u16, is_pressed: bool) {
        let is_first = self.pointer.held.is_empty();
        self.keyboard.alone = None;
        if is_pressed {
            self.pointer.held.push(code);
        } else {
            self.pointer.held.retain(|held| *held != code);
        }
        if is_pressed && is_first {
            self.click(time, code);
        }
        // Everything that the desktop does itself has taken the focus away.
        if let Some((key, _)) = self.pointer.focus {
            let serial = self.new_serial();
            let state = if is_pressed {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            self.tell_pointers(key, |pointer| {
                pointer.button(serial, time, code.into(), state)
            });
        }
        if self.pointer.held.is_empty() {
            self.keyboard.waiting = 0;
            self.tell_modifiers();
            let pressed = self.pointer.pressed.take();
            self.end_drag();
            self.look_below_pointer();
            if let Some((key, button)) = pressed
                && self.pointer.target == Target::Button(key, button)
            {
                self.use_button(key, button);
            }
        }
    }

    /// The first button is pressed.
    fn click(&mut self, time: u32, code: u16) {
        let target = self.pointer.target;
        let (window, popup) = match target {
            Target::Nothing => (None, None),
            Target::Surface(key, _) => {
                let shell = self.shell_of(key);
                (shell.and_then(|key| self.window_of(key)), shell)
            }
            Target::Title(key) | Target::Button(key, _) | Target::Border(key, _) => {
                (Some(key), None)
            }
        };
        self.close_popups(popup.filter(|key| self.popup(*key).is_some()));
        if let Some(key) = window
            && self.keyboard_window() != Some(key)
        {
            self.activate(key);
        }
        if let Some(key) = popup {
            self.click_panel(key);
        }
        if code != LEFT {
            return;
        }
        if let Some(key) = window
            && self.keyboard.pressed() == SUPER
        {
            self.start_move(key);
            return;
        }
        match target {
            Target::Title(key) => {
                let last = self.pointer.last_title_click.replace((key, time));
                let is_double = last.is_some_and(|(last, at)| {
                    last == key && time.wrapping_sub(at) < DOUBLE_CLICK_MILLIS
                });
                if is_double {
                    self.pointer.last_title_click = None;
                    self.use_button(key, Button::Maximize);
                } else {
                    self.start_move(key);
                }
            }
            Target::Button(key, button) => self.pointer.pressed = Some((key, button)),
            Target::Border(key, sides) => self.start_resize(key, sides),
            _ => {}
        }
    }

    fn use_button(&mut self, key: Key, button: Button) {
        let Some(window) = self.window(key) else {
            return;
        };
        match button {
            Button::Close => window.close(),
            Button::Minimize => self.minimize(key),
            Button::Maximize => {
                let is_large = window.size == Size::Maximized;
                self.change_size(
                    key,
                    if is_large {
                        Size::Normal
                    } else {
                        Size::Maximized
                    },
                );
            }
        }
    }

    /// The window or menu that a part belongs to.
    pub fn shell_of(&self, key: Key) -> Option<Key> {
        let mut key = key;
        while let Role::Part(parent) = self.surfaces.get(&key)?.role {
            key = parent;
        }
        let is_known = self.shells.contains_key(&key) || self.panels.contains_key(&key);
        is_known.then_some(key)
    }

    /// The user pulls a window, which only makes sense with a button held.
    pub fn start_move(&mut self, key: Key) {
        let size = self.window(key).map(|window| window.size);
        if size.is_none_or(|size| size == Size::Fullscreen) || !self.holds(key) {
            return;
        }
        self.focus_pointer(None);
        let (start, place) = (self.area(key).place(), self.pointer.place());
        self.pointer.drag = match size {
            Some(Size::Normal) => Drag::Move {
                key,
                at: place - start,
                start,
            },
            _ => Drag::Pull(key, place),
        };
    }

    /// The window gets the size back that it had, below the pointer, once that has moved a bit.
    fn pull_off(&mut self, key: Key, from: Point) {
        let way = self.pointer.place() - from;
        if way.x.abs().max(way.y.abs()) < PULL {
            return;
        }
        let large = self.area(key);
        // While it moves, it does not share the screen.
        self.pointer.drag = Drag::Move {
            key,
            at: from - large.place(),
            start: large.place(),
        };
        self.change_size(key, Size::Normal);
        let Some(shell) = self.shells.get(&key) else {
            self.pointer.drag = Drag::None;
            return;
        };
        let start = shell.place;
        let width = self.window(key).map_or(0, |window| window.wanted().0);
        let width = if width > 0 { width } else { large.width };
        let x = i64::from(from.x - large.x) * i64::from(width) / i64::from(large.width.max(1));
        self.pointer.drag = Drag::Move {
            key,
            at: Point::new(x as i32, from.y - large.y),
            start,
        };
    }

    /// A window that is left at an edge of the screen fills it, or its half.
    fn drop_at_edge(&mut self, key: Key, start: Point) {
        if self.is_tile(key) {
            return self.drop_tile(key);
        }
        let Some(size) = self.size_at_edge() else {
            return;
        };
        let shell = self.shells.get_mut(&key);
        // Without a move, this was only a click.
        if let Some(shell) = shell.filter(|shell| shell.place != start) {
            shell.place = start;
            self.change_size(key, size);
        }
    }

    /// What a window gets when it is let go here.
    fn size_at_edge(&self) -> Option<Size> {
        let place = self.pointer.place();
        match (place.x, place.y) {
            (0, _) => Some(Size::LeftHalf),
            (x, _) if x == self.size.0 - 1 => Some(Size::RightHalf),
            (_, 0) => Some(Size::Maximized),
            _ => None,
        }
    }

    /// Where the window goes that the user moves now, if it is let go.
    pub fn goal(&self) -> Option<Rect> {
        let Drag::Move { key, start, .. } = self.pointer.drag else {
            return None;
        };
        let is_moved = self.shells.get(&key).is_some_and(|it| it.place != start);
        if let Some((_, tile)) = self.tile_below_pointer(key).filter(|_| is_moved) {
            return Some(tile);
        }
        let size = self.size_at_edge().filter(|_| is_moved);
        size.and_then(|size| self.room(size))
    }

    pub fn start_resize(&mut self, key: Key, sides: u32) {
        let is_normal = self
            .window(key)
            .is_some_and(|window| window.size == Size::Normal);
        if !is_normal || sides == 0 || !self.holds(key) {
            return;
        }
        self.focus_pointer(None);
        let area = self.area(key);
        self.pointer.drag = Drag::Resize {
            key,
            sides,
            from: self.pointer.place(),
            size: (area.width, area.height),
        };
        if let Some(window) = self.window_mut(key) {
            window.anchor = (
                (sides & ON_LEFT != 0).then(|| area.right()),
                (sides & TOP != 0).then(|| area.bottom()),
            );
        }
        self.configure(key);
    }

    /// Whether the user holds a button that was pressed in this window.
    fn holds(&self, key: Key) -> bool {
        let window = match self.pointer.target {
            Target::Nothing => None,
            Target::Surface(key, _) => self.shell_of(key).and_then(|key| self.window_of(key)),
            Target::Title(key) | Target::Button(key, _) | Target::Border(key, _) => Some(key),
        };
        !self.pointer.held.is_empty() && window == Some(key)
    }

    pub fn is_resizing(&self, key: Key) -> bool {
        matches!(self.pointer.drag, Drag::Resize { key: other, .. } if other == key)
    }

    fn end_drag(&mut self) {
        self.drop_pulled();
        match std::mem::take(&mut self.pointer.drag) {
            Drag::Resize { key, .. } => self.configure(key),
            Drag::Move { key, start, .. } => self.drop_at_edge(key, start),
            Drag::Pull(..) | Drag::None => {}
        }
    }

    /// The window that the mouse moves now.
    pub fn moved_window(&self) -> Option<Key> {
        match self.pointer.drag {
            Drag::Move { key, .. } => Some(key),
            _ => None,
        }
    }

    /// The mouse no longer moves or resizes anything.
    pub fn let_go(&mut self) {
        if let Drag::Resize { key, .. } = std::mem::take(&mut self.pointer.drag) {
            self.configure(key);
        }
    }

    /// The window is gone.
    pub fn stop_drag(&mut self, key: Key) {
        let (Drag::Move { key: dragged, .. }
        | Drag::Pull(dragged, _)
        | Drag::Resize { key: dragged, .. }) = self.pointer.drag
        else {
            return;
        };
        if dragged == key {
            self.pointer.drag = Drag::None;
        }
    }

    fn wheel(&mut self, time: u32, x: i32, y: i32) {
        let Some((key, _)) = self.pointer.focus else {
            return;
        };
        self.tell_pointers(key, |pointer| {
            if pointer.version() >= 5 {
                pointer.axis_source(AxisSource::Wheel);
            }
            for (axis, steps) in [(Axis::HorizontalScroll, x), (Axis::VerticalScroll, y)] {
                if steps == 0 {
                    continue;
                }
                if (5..8).contains(&pointer.version()) {
                    pointer.axis_discrete(axis, steps);
                }
                pointer.axis(time, axis, f64::from(steps) * STEP);
            }
        });
    }

    // The keyboard

    pub fn has_keyboard(&self, key: Key) -> bool {
        self.keyboard.focus == Some(key)
    }

    pub fn keyboard_key(&self) -> Option<Key> {
        self.keyboard.focus
    }

    /// The window that is active, also while one of its menus has the keys.
    pub fn keyboard_window(&self) -> Option<Key> {
        self.keyboard.focus.and_then(|key| self.window_of(key))
    }

    pub fn keyboard_surface(&self) -> Option<&WlSurface> {
        let surface = self.surfaces.get(&self.keyboard.focus?)?;
        Some(&surface.resource)
    }

    pub fn focus_keyboard(&mut self, key: Option<Key>) {
        if self.is_locked && key.is_some_and(|key| !self.is_of_locker(key)) {
            return;
        }
        let before = self.keyboard.focus;
        let is_kept = !self.is_locked
            && self.panel_with_keys().is_some_and(|panel| {
                let root = key.map(|key| self.root_of(key));
                // Another one of this kind may be above it.
                root != Some(panel) && !root.is_some_and(|root| self.panels.contains_key(&root))
            });
        if before == key || is_kept {
            return;
        }
        let window = self.keyboard_window();
        let serial = self.new_serial();
        if let Some(surface) = before.and_then(|key| self.surfaces.get(&key)) {
            for keyboard in of_same_client(&self.keyboard.resources, &surface.resource) {
                keyboard.leave(serial, &surface.resource);
            }
        }
        self.keyboard.focus = key;
        self.keyboard.sent = (self.keyboard.pressed(), self.keyboard.locked);
        if let Some(surface) = key.and_then(|key| self.surfaces.get(&key)) {
            let is_same = |id| surface.resource.id().same_client_as(&id);
            let last = before.and_then(|key| self.surfaces.get(&key));
            if !last.is_some_and(|last| is_same(last.resource.id())) {
                self.offer_clipboard(&surface.resource);
            }
            for keyboard in of_same_client(&self.keyboard.resources, &surface.resource) {
                self.enter_keyboard(keyboard, key, serial);
            }
        }
        // Both windows look different now.
        let now = self.keyboard_window();
        if window != now {
            window
                .into_iter()
                .chain(now)
                .for_each(|key| self.configure(key));
        }
        self.wants_frame = true;
    }

    fn enter_keyboard(&self, keyboard: &WlKeyboard, key: Option<Key>, serial: u32) {
        let Some(surface) = key.and_then(|key| self.surfaces.get(&key)) else {
            return;
        };
        let used = &self.keyboard.used;
        let held = self
            .keyboard
            .held
            .iter()
            .filter(|code| !used.contains(code));
        let held = held
            .flat_map(|code| u32::from(*code).to_ne_bytes())
            .collect();
        keyboard.enter(serial, &surface.resource, held);
        let (pressed, locked) = self.keyboard.sent;
        keyboard.modifiers(serial, pressed, 0, locked, 0);
    }

    fn key(&mut self, time: u32, code: u16, is_pressed: bool) {
        let keyboard = &mut self.keyboard;
        let own = modifier(code);
        if !is_pressed && keyboard.alone == Some(code) {
            if own == SUPER {
                self.wants_launcher = !self.is_locked;
            } else if self.settings.has_sticky_keys {
                keyboard.stick(own);
            }
        }
        let is_alone = is_pressed && own != 0 && keyboard.held.is_empty();
        keyboard.alone = is_alone.then_some(code);
        if is_pressed {
            keyboard.held.push(code);
            keyboard.locked ^= match code {
                58 => CAPS,
                69 => NUM,
                _ => 0,
            };
        } else {
            keyboard.held.retain(|held| *held != code);
        }
        let was_used = keyboard.used.contains(&code);
        self.choose_action();
        let keyboard = &mut self.keyboard;
        keyboard.used.retain(|used| *used != code);
        if is_pressed
            && ((code == KEY_ESCAPE && !self.is_locked && self.cancel_pull())
                || self.shortcut(code))
        {
            self.keyboard.used.push(code);
            self.keyboard.waiting = 0;
            self.tell_modifiers();
            return;
        }
        let serial = self.new_serial();
        let state = if is_pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        let surface = self.keyboard.focus.and_then(|key| self.surfaces.get(&key));
        if let Some(surface) = surface.filter(|_| !was_used) {
            for keyboard in of_same_client(&self.keyboard.resources, &surface.resource) {
                keyboard.key(serial, time, code.into(), state);
            }
        }
        if is_pressed && own == 0 {
            self.keyboard.waiting = 0;
        }
        self.tell_modifiers();
    }

    /// Tells the program that has the keyboard which keys like Shift count now.
    fn tell_modifiers(&mut self) {
        let modifiers = (self.keyboard.pressed(), self.keyboard.locked);
        if modifiers == self.keyboard.sent {
            return;
        }
        let serial = self.new_serial();
        let Some(surface) = self.keyboard.focus.and_then(|key| self.surfaces.get(&key)) else {
            return;
        };
        for keyboard in of_same_client(&self.keyboard.resources, &surface.resource) {
            keyboard.modifiers(serial, modifiers.0, 0, modifiers.1, 0);
        }
        self.keyboard.sent = modifiers;
    }

    /// Whether the pointer is on something of the program that this belongs to.
    fn has_pointer(&self, resource: &impl Resource) -> bool {
        let focus = self.pointer.focus;
        let surface = focus.and_then(|(key, _)| self.surfaces.get(&key));
        surface.is_some_and(|it| it.resource.id().same_client_as(&resource.id()))
    }

    /// The surface is gone.
    pub fn forget_focus(&mut self, key: Key) {
        if self.pointer.focus.is_some_and(|(focus, _)| focus == key) {
            self.pointer.focus = None;
            self.pointer.target = Target::Nothing;
            self.pointer.cursor = Cursor::Shape(Shape::Arrow);
        }
        if matches!(self.pointer.cursor, Cursor::Surface(cursor, _) if cursor == key) {
            self.pointer.cursor = Cursor::Hidden;
        }
        if self.keyboard.focus == Some(key) {
            self.keyboard.focus = None;
        }
    }
}

impl GlobalDispatch<WlSeat, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlSeat>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let seat = data.init(resource, ());
        seat.capabilities(Capability::Pointer | Capability::Keyboard);
        if seat.version() >= 2 {
            seat.name(String::from("seat0"));
        }
    }
}

impl Dispatch<WlSeat, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WlSeat,
        request: wl_seat::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        match request {
            wl_seat::Request::GetPointer { id } => {
                let pointer = data.init(id, ());
                // A program may ask after its window has appeared below the pointer.
                if let Some((key, origin)) = desktop.pointer.focus
                    && let Some(surface) = desktop.surfaces.get(&key)
                    && surface.resource.id().same_client_as(&pointer.id())
                {
                    let (x, y) = desktop.pointer.within(origin);
                    let serial = desktop.pointer.enter_serial;
                    pointer.enter(serial, &surface.resource, x, y);
                    if pointer.version() >= 5 {
                        pointer.frame();
                    }
                }
                desktop.pointer.resources.push(pointer);
            }
            wl_seat::Request::GetKeyboard { id } => {
                let keyboard = data.init(id, ());
                desktop.keyboard.describe_to(&keyboard);
                desktop.tell_repeat(&keyboard);
                let focus = desktop.keyboard.focus;
                let surface = focus.and_then(|key| desktop.surfaces.get(&key));
                let is_there = surface
                    .is_some_and(|surface| surface.resource.id().same_client_as(&keyboard.id()));
                if is_there {
                    let serial = desktop.new_serial();
                    desktop.enter_keyboard(&keyboard, focus, serial);
                }
                desktop.keyboard.resources.push(keyboard);
            }
            wl_seat::Request::GetTouch { id } => {
                data.init(id, ());
                resource.post_error(wl_seat::Error::MissingCapability, "nothing can be touched");
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WlPointer,
        request: wl_pointer::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        let wl_pointer::Request::SetCursor {
            surface,
            hotspot_x,
            hotspot_y,
            ..
        } = request
        else {
            return;
        };
        let key = surface.as_ref().map(key_of);
        if let Some(key) = key
            && !desktop.give_role(key, Role::Cursor)
        {
            resource.post_error(wl_pointer::Error::Role, "the surface has another role");
            return;
        }
        // Only the program below the pointer decides.
        if desktop.has_pointer(resource) {
            desktop.pointer.cursor = match key {
                Some(key) => Cursor::Surface(key, Point::new(hotspot_x, hotspot_y)),
                None => Cursor::Hidden,
            };
            desktop.wants_frame = true;
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, resource: &WlPointer, (): &()) {
        desktop.pointer.resources.retain(|other| other != resource);
    }
}

impl GlobalDispatch<WpCursorShapeManagerV1, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WpCursorShapeManagerV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        data.init(resource, ());
    }
}

impl Dispatch<WpCursorShapeManagerV1, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WpCursorShapeManagerV1,
        request: wp_cursor_shape_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        use wp_cursor_shape_manager_v1::Request;
        match request {
            Request::GetPointer {
                cursor_shape_device,
                ..
            }
            | Request::GetTabletToolV2 {
                cursor_shape_device,
                ..
            } => {
                data.init(cursor_shape_device, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<WpCursorShapeDeviceV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &WpCursorShapeDeviceV1,
        request: wp_cursor_shape_device_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        use wp_cursor_shape_device_v1::Shape as Wanted;
        let wp_cursor_shape_device_v1::Request::SetShape { shape, .. } = request else {
            return;
        };
        let WEnum::Value(wanted) = shape else {
            let error = wp_cursor_shape_device_v1::Error::InvalidShape;
            resource.post_error(error, "there is no such shape");
            return;
        };
        let shape = match wanted {
            Wanted::Text | Wanted::VerticalText => Shape::Text,
            Wanted::Pointer | Wanted::Grab | Wanted::Grabbing => Shape::Hand,
            Wanted::Crosshair | Wanted::Cell => Shape::Cross,
            Wanted::NoDrop | Wanted::NotAllowed => Shape::Not,
            Wanted::Move | Wanted::AllScroll | Wanted::AllResize => Shape::Move,
            Wanted::EResize | Wanted::WResize | Wanted::EwResize | Wanted::ColResize => {
                Shape::LeftRight
            }
            Wanted::NResize | Wanted::SResize | Wanted::NsResize | Wanted::RowResize => {
                Shape::UpDown
            }
            Wanted::NwResize | Wanted::SeResize | Wanted::NwseResize => Shape::Falling,
            Wanted::NeResize | Wanted::SwResize | Wanted::NeswResize => Shape::Rising,
            _ => Shape::Arrow,
        };
        if desktop.has_pointer(resource) {
            desktop.pointer.cursor = Cursor::Shape(shape);
            desktop.wants_frame = true;
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlKeyboard,
        _: wl_keyboard::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }

    fn destroyed(desktop: &mut Self, _: ClientId, resource: &WlKeyboard, (): &()) {
        desktop.keyboard.resources.retain(|other| other != resource);
    }
}

impl Dispatch<WlTouch, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlTouch,
        _: wl_touch::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}
