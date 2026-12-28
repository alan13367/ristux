//! Windows and menus: `xdg-shell`, and who draws the frame of a window.

use std::sync::{Mutex, PoisonError};

use wayland_protocols::xdg::{
    decoration::zv1::server::{
        zxdg_decoration_manager_v1::{self, ZxdgDecorationManagerV1},
        zxdg_toplevel_decoration_v1::{self, Mode, ZxdgToplevelDecorationV1},
    },
    shell::server::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::{self, Anchor, ConstraintAdjustment, Gravity, XdgPositioner},
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, ResizeEdge, State, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId,
};

use crate::{
    Program,
    desktop::Desktop,
    geometry::{Point, Rect},
    surfaces::{Key, Role, key_of},
};

/// How far a new window is from the one before.
const CASCADE: i32 = 32;
const SMALLEST: i32 = 64;

/// A surface that is a window or a menu.
pub struct Shell {
    resource: XdgSurface,
    /// The part of the surface that counts, without a shadow, for example.
    geometry: Option<Rect>,
    next_geometry: Option<Rect>,
    /// The program knows its size and may draw.
    is_configured: bool,
    pub is_shown: bool,
    /// Where the upper left corner of its geometry is on the screen.
    pub place: Point,
    pub kind: Kind,
}

pub enum Kind {
    None,
    Window(Window),
    Popup(Popup),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Size {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
    LeftHalf,
    RightHalf,
    /// It shares the workspace with others.
    Tiled,
}

pub struct Window {
    resource: XdgToplevel,
    pub title: String,
    pub app: String,
    decoration: Option<ZxdgToplevelDecorationV1>,
    /// The desktop draws its title, and not the program.
    pub has_frame: bool,
    /// How high the title is, if there is one.
    pub frame_height: i32,
    pub size: Size,
    /// Where it was before it became large.
    normal: Option<Rect>,
    /// What the program was asked for. Zeros leave it to the program.
    wanted: (i32, i32),
    smallest: (i32, i32),
    largest: (i32, i32),
    pub is_minimized: bool,
    /// The workspace, from 0.
    pub space: usize,
    /// Its place, together with the title, while it shares the workspace.
    pub tile: Rect,
    pub parent: Option<Key>,
    /// The corner that stays where it is while the size changes: the right side, and the bottom.
    pub anchor: (Option<i32>, Option<i32>),
}

pub struct Popup {
    resource: XdgPopup,
    parent: Key,
    /// It gets the keys, and a click elsewhere closes it.
    pub has_grab: bool,
}

/// How a program describes the place of a menu.
#[derive(Clone, Copy, Debug)]
pub struct Positioner {
    size: (i32, i32),
    /// Around the button that opens it, for example, in the geometry of the parent.
    around: Rect,
    anchor: Anchor,
    gravity: Gravity,
    adjustment: ConstraintAdjustment,
    offset: Point,
}

impl Default for Positioner {
    fn default() -> Self {
        Self {
            size: (0, 0),
            around: Rect::default(),
            anchor: Anchor::None,
            gravity: Gravity::None,
            adjustment: ConstraintAdjustment::empty(),
            offset: Point::default(),
        }
    }
}

/// A side as -1, 0, or 1 on both axes.
fn sides_of_anchor(anchor: Anchor) -> (i32, i32) {
    match anchor {
        Anchor::Top => (0, -1),
        Anchor::Bottom => (0, 1),
        Anchor::Left => (-1, 0),
        Anchor::Right => (1, 0),
        Anchor::TopLeft => (-1, -1),
        Anchor::BottomLeft => (-1, 1),
        Anchor::TopRight => (1, -1),
        Anchor::BottomRight => (1, 1),
        _ => (0, 0),
    }
}

fn sides_of_gravity(gravity: Gravity) -> (i32, i32) {
    match gravity {
        Gravity::Top => (0, -1),
        Gravity::Bottom => (0, 1),
        Gravity::Left => (-1, 0),
        Gravity::Right => (1, 0),
        Gravity::TopLeft => (-1, -1),
        Gravity::BottomLeft => (-1, 1),
        Gravity::TopRight => (1, -1),
        Gravity::BottomRight => (1, 1),
        _ => (0, 0),
    }
}

/// What a menu may do on one axis to fit on the screen.
struct Axis {
    start: i32,
    len: i32,
    anchor: i32,
    gravity: i32,
    offset: i32,
    size: i32,
    flips: bool,
    slides: bool,
    shrinks: bool,
}

impl Axis {
    fn place(&self, anchor: i32, gravity: i32, offset: i32) -> i32 {
        let point = self.start + self.len * (anchor + 1) / 2;
        point + self.size * (gravity - 1) / 2 + offset
    }

    /// The start and the size, between 0 and `limit`.
    fn fit(&self, limit: i32) -> (i32, i32) {
        let fits = |start: i32| start >= 0 && start + self.size <= limit;
        let mut start = self.place(self.anchor, self.gravity, self.offset);
        if self.flips && !fits(start) {
            let other = self.place(-self.anchor, -self.gravity, -self.offset);
            if fits(other) {
                start = other;
            }
        }
        if self.slides && !fits(start) {
            start = start.min(limit - self.size).max(0);
        }
        if self.shrinks && !fits(start) {
            let end = (start + self.size).min(limit);
            let start = start.clamp(0, limit - 1);
            return (start, (end - start).max(1));
        }
        (start, self.size)
    }
}

impl Positioner {
    fn is_complete(&self) -> bool {
        self.size.0 > 0 && self.size.1 > 0 && self.around.width >= 0 && self.around.height >= 0
    }

    /// The place on a screen, for a parent whose geometry starts at `parent`.
    fn place(&self, parent: Point, screen: (i32, i32)) -> Rect {
        let around = self.around.moved(parent);
        let (anchor, gravity) = (sides_of_anchor(self.anchor), sides_of_gravity(self.gravity));
        let may = |adjustment| self.adjustment.contains(adjustment);
        let (x, width) = Axis {
            start: around.x,
            len: around.width,
            anchor: anchor.0,
            gravity: gravity.0,
            offset: self.offset.x,
            size: self.size.0,
            flips: may(ConstraintAdjustment::FlipX),
            slides: may(ConstraintAdjustment::SlideX),
            shrinks: may(ConstraintAdjustment::ResizeX),
        }
        .fit(screen.0);
        let (y, height) = Axis {
            start: around.y,
            len: around.height,
            anchor: anchor.1,
            gravity: gravity.1,
            offset: self.offset.y,
            size: self.size.1,
            flips: may(ConstraintAdjustment::FlipY),
            slides: may(ConstraintAdjustment::SlideY),
            shrinks: may(ConstraintAdjustment::ResizeY),
        }
        .fit(screen.1);
        Rect::new(x, y, width, height)
    }
}

impl Window {
    pub fn title_height(&self) -> i32 {
        let has_title = self.has_frame && self.size != Size::Fullscreen;
        if has_title { self.frame_height } else { 0 }
    }

    /// The nearest size that the program allows.
    pub fn limit(&self, (width, height): (i32, i32)) -> (i32, i32) {
        let limit = |wanted: i32, smallest: i32, largest: i32| {
            let largest = if largest > 0 { largest } else { i32::MAX };
            wanted.min(largest).max(smallest).max(SMALLEST)
        };
        (
            limit(width, self.smallest.0, self.largest.0),
            limit(height, self.smallest.1, self.largest.1),
        )
    }

    /// Dialogs stay above, and so do windows that have only one size.
    pub fn can_be_tile(&self) -> bool {
        let is_fixed = self.largest.0 > 0 && self.largest == self.smallest;
        self.parent.is_none() && !is_fixed
    }

    pub fn close(&self) {
        self.resource.close();
    }

    /// The size that the program was asked for, or zeros.
    pub fn wanted(&self) -> (i32, i32) {
        self.wanted
    }
}

impl Shell {
    /// Gives a window all of an area, together with its title.
    fn fill(&mut self, room: Rect) {
        if let Kind::Window(window) = &mut self.kind {
            let title = window.title_height();
            window.wanted = (room.width, room.height - title);
            self.place = room.place() + Point::new(0, title);
        }
    }
}

impl Desktop {
    pub fn window(&self, key: Key) -> Option<&Window> {
        match &self.shells.get(&key)?.kind {
            Kind::Window(window) => Some(window),
            _ => None,
        }
    }

    pub fn window_mut(&mut self, key: Key) -> Option<&mut Window> {
        match &mut self.shells.get_mut(&key)?.kind {
            Kind::Window(window) => Some(window),
            _ => None,
        }
    }

    pub fn popup(&self, key: Key) -> Option<&Popup> {
        match &self.shells.get(&key)?.kind {
            Kind::Popup(popup) => Some(popup),
            _ => None,
        }
    }

    /// The part of a window or menu that counts, on the screen.
    pub fn area(&self, key: Key) -> Rect {
        if let Some(panel) = self.panels.get(&key) {
            return panel.area;
        }
        let Some(shell) = self.shells.get(&key) else {
            return Rect::default();
        };
        let geometry = self.geometry(key);
        Rect::at(shell.place, (geometry.width, geometry.height))
    }

    fn geometry(&self, key: Key) -> Rect {
        let shell = self.shells.get(&key).and_then(|shell| shell.geometry);
        let surface = self.surfaces.get(&key).map(|surface| surface.area());
        shell.or(surface).unwrap_or_default()
    }

    /// Where the surface itself starts, which may be more than what counts.
    pub fn origin(&self, key: Key) -> Point {
        if let Some(panel) = self.panels.get(&key) {
            return panel.area.place();
        }
        let place = self
            .shells
            .get(&key)
            .map_or(Point::default(), |shell| shell.place);
        place - self.geometry(key).place()
    }

    /// The window or panel that a menu, or a menu of a menu, belongs to.
    pub fn root_of(&self, key: Key) -> Key {
        let mut key = key;
        // This ends, because `is_within` was asked when it got its parent.
        while let Some(popup) = self.popup(key) {
            key = popup.parent;
        }
        key
    }

    pub fn window_of(&self, key: Key) -> Option<Key> {
        let root = self.root_of(key);
        self.window(root).map(|_| root)
    }

    /// The menu of a panel gets its parent later than others.
    pub fn set_popup_parent(&mut self, popup: &XdgPopup, parent: Key) {
        let Some(data) = popup.data::<PopupData>() else {
            return;
        };
        if let Some(shell) = self.shells.get_mut(&data.key)
            && let Kind::Popup(popup) = &mut shell.kind
            && !shell.is_configured
        {
            popup.parent = parent;
        }
    }

    /// Moves windows whose title could no longer be reached into the screen.
    pub fn bring_back(&mut self) {
        let work = self.work;
        for shell in self.shells.values_mut() {
            let Kind::Window(window) = &shell.kind else {
                continue;
            };
            if window.size != Size::Normal {
                continue;
            }
            let title = window.title_height();
            let size = shell.geometry.map_or((0, 0), |it| (it.width, it.height));
            let within = |place: i32, size: i32, first: i32, len: i32| {
                place.min(first + len - size).max(first)
            };
            shell.place.x = within(shell.place.x, size.0, work.x, work.width);
            shell.place.y = within(shell.place.y, size.1, work.y + title, work.height - title);
        }
    }

    /// Gives a large window all of its room again.
    pub fn place_again(&mut self, key: Key) {
        let room = self.room_of(key, self.window(key).map(|it| it.size));
        let Some((shell, room)) = self.shells.get_mut(&key).zip(room) else {
            return;
        };
        shell.fill(room);
        if shell.is_configured {
            self.configure(key);
        }
    }

    fn room_of(&self, key: Key, size: Option<Size>) -> Option<Rect> {
        match size? {
            Size::Tiled => self.window(key).map(|window| window.tile),
            size => self.room(size),
        }
    }

    /// The place of a window that does not choose it itself, together with its title.
    pub fn room(&self, size: Size) -> Option<Rect> {
        let work = self.work;
        let left = work.width / 2;
        Some(match size {
            Size::Normal | Size::Tiled => return None,
            Size::Maximized => work,
            Size::Fullscreen => Rect::at(Point::default(), self.size),
            Size::LeftHalf => Rect::new(work.x, work.y, left, work.height),
            Size::RightHalf => Rect::new(work.x + left, work.y, work.width - left, work.height),
        })
    }

    /// Whether a menu is another one, or was opened from it.
    fn is_within(&self, key: Key, outer: Key) -> bool {
        let mut next = Some(key);
        while let Some(key) = next {
            if key == outer {
                return true;
            }
            next = self.popup(key).map(|popup| popup.parent);
        }
        false
    }

    /// Tells a program the size and the state of its window.
    pub fn configure(&mut self, key: Key) {
        let is_active = self.keyboard_window() == Some(key);
        let is_resizing = self.is_resizing(key);
        let serial = self.new_serial();
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        let Kind::Window(window) = &shell.kind else {
            return;
        };
        // The sides that touch something, for programs that would draw a shadow there.
        let is_half = matches!(window.size, Size::LeftHalf | Size::RightHalf | Size::Tiled)
            && window.resource.version() >= 2;
        let states = [
            (is_half, State::TiledTop),
            (is_half, State::TiledBottom),
            (is_half, State::TiledLeft),
            (is_half, State::TiledRight),
            (window.size == Size::Maximized, State::Maximized),
            (window.size == Size::Fullscreen, State::Fullscreen),
            (is_resizing, State::Resizing),
            (is_active, State::Activated),
        ];
        let states = states.into_iter().filter(|(is_so, _)| *is_so);
        let states = states
            .flat_map(|(_, state)| u32::from(state).to_ne_bytes())
            .collect();
        let (width, height) = window.wanted;
        if !shell.is_configured && window.resource.version() >= 4 {
            // The program chooses the size, but not more than there is room for.
            let title = window.title_height();
            let room = (self.work.width, self.work.height - title);
            window.resource.configure_bounds(room.0, room.1);
        }
        window.resource.configure(width, height, states);
        shell.resource.configure(serial);
        shell.is_configured = true;
    }

    /// A program has drawn something new, or has taken away its picture.
    pub fn shell_has_new_contents(&mut self, key: Key) {
        let has_picture = self
            .surfaces
            .get(&key)
            .is_some_and(|it| it.picture.is_some());
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        if let Some(geometry) = shell.next_geometry.take() {
            shell.geometry = Some(geometry);
        }
        if has_picture && !shell.is_configured {
            let error = xdg_surface::Error::UnconfiguredBuffer;
            shell
                .resource
                .post_error(error, "the first commit comes without a buffer");
            return;
        }
        let (is_configured, is_shown) = (shell.is_configured, shell.is_shown);
        match &shell.kind {
            Kind::None => {}
            Kind::Window(_) if !is_configured => self.configure(key),
            Kind::Popup(_) if !is_configured => self.configure_popup(key, None),
            _ if has_picture && !is_shown => self.show_shell(key),
            _ if !has_picture && is_shown => self.hide_shell(key),
            _ => self.keep_anchor(key),
        }
    }

    /// The corner opposite to the one that the user pulls stays where it is.
    fn keep_anchor(&mut self, key: Key) {
        let geometry = self.geometry(key);
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        if let Kind::Window(window) = &shell.kind {
            if let Some(right) = window.anchor.0 {
                shell.place.x = right - geometry.width;
            }
            if let Some(bottom) = window.anchor.1 {
                shell.place.y = bottom - geometry.height;
            }
        }
    }

    fn show_shell(&mut self, key: Key) {
        let geometry = self.geometry(key);
        let work = self.work;
        let room = self.room_of(key, self.window(key).map(|it| it.size));
        // Dialogs come where their window is.
        let parent = self.window(key).and_then(|window| window.parent);
        let space = parent.and_then(|parent| self.window(parent));
        let space = space.map_or(self.spaces.current, |parent| parent.space);
        if let Some(window) = self.window_mut(key) {
            window.space = space;
        }
        let count = self.stack.len() as i32;
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        shell.is_shown = true;
        if let Kind::Window(window) = &shell.kind {
            let title = window.title_height();
            match room {
                None => {
                    // In the middle, but new ones do not hide the last one.
                    let step = count % 6 * CASCADE;
                    let middle = |start: i32, len: i32, size: i32| {
                        let last = (start + len - size).max(start);
                        (start + (len - size) / 2 + step).clamp(start, last)
                    };
                    let height = geometry.height + title;
                    shell.place = Point::new(
                        middle(work.x, work.width, geometry.width),
                        middle(work.y, work.height, height) + title,
                    );
                }
                Some(room) => shell.place = room.place() + Point::new(0, title),
            }
            self.stack.push(key);
            // Nothing takes the user to another workspace unasked.
            if space == self.spaces.current {
                self.activate(key);
            }
        } else {
            self.popups.push(key);
            if self.popup(key).is_some_and(|popup| popup.has_grab) {
                self.focus_keyboard(Some(key));
            }
        }
        self.wants_frame = true;
    }

    pub fn hide_shell(&mut self, key: Key) {
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        shell.is_configured = false;
        if !std::mem::take(&mut shell.is_shown) {
            return;
        }
        self.stop_drag(key);
        self.stack.retain(|other| *other != key);
        self.popups.retain(|other| *other != key);
        if self.has_keyboard(key) {
            // The menu below, its window, or the next window.
            let next = self.popup(key).map(|popup| popup.parent);
            let next = next.or_else(|| self.uppermost());
            match next {
                Some(next) if self.window(next).is_some() => self.activate(next),
                next => self.focus_keyboard(next),
            }
        }
        self.wants_frame = true;
    }

    /// The last window that the user sees.
    pub fn uppermost(&self) -> Option<Key> {
        let is_visible = |key: &&Key| self.is_visible(**key);
        self.stack.iter().rev().find(is_visible).copied()
    }

    /// A window and those that belong to it, from the bottom to the top.
    pub fn family(&self, key: Key) -> Vec<Key> {
        let mut front = vec![key];
        let mut at = 0;
        while at < front.len() {
            let parent = front[at];
            let children = self.stack.iter().copied().filter(|child| {
                let window = self.window(*child);
                window.is_some_and(|it| it.parent == Some(parent)) && !front.contains(child)
            });
            front.extend(children.collect::<Vec<_>>());
            at += 1;
        }
        front
    }

    /// Brings a window to the front, together with those that belong to it, and gives it the keys.
    pub fn activate(&mut self, key: Key) {
        if let Some(window) = self.window_mut(key) {
            window.is_minimized = false;
        }
        if let Some(space) = self.window(key).map(|window| window.space) {
            self.show_space(space);
        }
        // Dialogs stay above their window.
        let mut front = self.family(key);
        self.stack.retain(|other| !front.contains(other));
        self.stack.append(&mut front);
        self.focus_keyboard(Some(key));
        self.wants_frame = true;
    }

    pub fn minimize(&mut self, key: Key) {
        if let Some(window) = self.window_mut(key) {
            window.is_minimized = true;
        }
        match self.uppermost() {
            Some(next) => self.activate(next),
            None => self.focus_keyboard(None),
        }
        self.wants_frame = true;
    }

    pub fn resize(&mut self, key: Key, size: (i32, i32)) {
        if let Some(window) = self.window_mut(key) {
            let size = window.limit(size);
            if window.wanted != size {
                window.wanted = size;
                self.configure(key);
            }
        }
    }

    pub fn change_size(&mut self, key: Key, size: Size) {
        let size = if size == Size::Normal && self.is_tile(key) {
            Size::Tiled
        } else {
            size
        };
        let (area, room) = (self.area(key), self.room_of(key, Some(size)));
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        let Kind::Window(window) = &mut shell.kind else {
            return;
        };
        if window.size == size {
            // The program waits for an answer in any case.
            if shell.is_configured {
                self.configure(key);
            }
            return;
        }
        if window.size == Size::Normal && shell.is_shown {
            window.normal = Some(area);
        }
        window.size = size;
        window.anchor = (None, None);
        match room {
            None => {
                let normal = window.normal.take();
                window.wanted = normal.map_or((0, 0), |area| (area.width, area.height));
                shell.place = normal.map_or(shell.place, Rect::place);
            }
            Some(room) => shell.fill(room),
        }
        if shell.is_configured {
            self.configure(key);
        }
        self.wants_frame = true;
    }

    fn configure_popup(&mut self, key: Key, new: Option<(Positioner, u32)>) {
        let screen = self.size;
        let serial = self.new_serial();
        let Some(popup) = self.popup(key) else {
            return;
        };
        let parent = self.area(popup.parent).place();
        let Some(shell) = self.shells.get_mut(&key) else {
            return;
        };
        let Kind::Popup(popup) = &shell.kind else {
            return;
        };
        let positioner = new.map(|(positioner, _)| positioner).or_else(|| {
            let data = popup.resource.data::<PopupData>()?;
            Some(data.positioner)
        });
        let area = positioner.unwrap_or_default().place(parent, screen);
        if let Some((_, token)) = new {
            popup.resource.repositioned(token);
        }
        let place = area.place() - parent;
        popup
            .resource
            .configure(place.x, place.y, area.width, area.height);
        shell.place = area.place();
        shell.resource.configure(serial);
        shell.is_configured = true;
        self.wants_frame = true;
    }

    /// Closes the menus that do not belong to a click there.
    pub fn close_popups(&mut self, except: Option<Key>) {
        let mut stays = Vec::new();
        let mut next = except;
        while let Some(key) = next {
            stays.push(key);
            next = self.popup(key).map(|popup| popup.parent);
        }
        for key in self.popups.clone().into_iter().rev() {
            let has_grab = self.popup(key).is_some_and(|popup| popup.has_grab);
            if has_grab && !stays.contains(&key) {
                if let Some(popup) = self.popup(key) {
                    popup.resource.popup_done();
                }
                self.hide_shell(key);
            }
        }
    }

    /// The surface is gone, or is no window any more.
    pub fn forget_shell(&mut self, key: Key) {
        self.hide_shell(key);
        self.shells.remove(&key);
        for shell in self.shells.values_mut() {
            if let Kind::Window(window) = &mut shell.kind
                && window.parent == Some(key)
            {
                window.parent = None;
            }
        }
    }
}

macro_rules! global {
    ($interface:ty) => {
        impl GlobalDispatch<$interface, ()> for Desktop {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                resource: New<$interface>,
                (): &(),
                data: &mut DataInit<Self>,
            ) {
                data.init(resource, ());
            }
        }
    };
}

global!(XdgWmBase);
global!(ZxdgDecorationManagerV1);

impl Dispatch<XdgWmBase, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &XdgWmBase,
        request: xdg_wm_base::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        match request {
            xdg_wm_base::Request::CreatePositioner { id } => {
                data.init(id, Mutex::new(Positioner::default()));
            }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                let key = key_of(&surface);
                let shell = data.init(id, key);
                let Some(surface) = desktop.surfaces.get(&key) else {
                    return;
                };
                let is_free = matches!(surface.role, Role::None | Role::Window | Role::Popup);
                if !is_free || desktop.shells.contains_key(&key) {
                    let error = xdg_wm_base::Error::Role;
                    resource.post_error(error, "the surface has another role");
                    return;
                }
                let shell = Shell {
                    resource: shell,
                    geometry: None,
                    next_geometry: None,
                    is_configured: false,
                    is_shown: false,
                    place: Point::default(),
                    kind: Kind::None,
                };
                desktop.shells.insert(key, shell);
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgPositioner, Mutex<Positioner>> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        resource: &XdgPositioner,
        request: xdg_positioner::Request,
        positioner: &Mutex<Positioner>,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        // Far more than any screen, so that nothing can wrap around later.
        const FAR: i32 = 1 << 20;
        let near = |number: i32| number.clamp(-FAR, FAR);
        let mut positioner = positioner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut is_wrong = false;
        match request {
            xdg_positioner::Request::SetSize { width, height } => {
                is_wrong = width < 1 || height < 1;
                positioner.size = (near(width), near(height));
            }
            xdg_positioner::Request::SetAnchorRect {
                x,
                y,
                width,
                height,
            } => {
                is_wrong = width < 0 || height < 0;
                positioner.around = Rect::new(near(x), near(y), near(width), near(height));
            }
            xdg_positioner::Request::SetAnchor {
                anchor: WEnum::Value(anchor),
            } => {
                positioner.anchor = anchor;
            }
            xdg_positioner::Request::SetGravity {
                gravity: WEnum::Value(gravity),
            } => {
                positioner.gravity = gravity;
            }
            xdg_positioner::Request::SetConstraintAdjustment {
                constraint_adjustment: WEnum::Value(adjustment),
            } => positioner.adjustment = adjustment,
            xdg_positioner::Request::SetOffset { x, y } => {
                positioner.offset = Point::new(near(x), near(y));
            }
            _ => {}
        }
        if is_wrong {
            resource.post_error(xdg_positioner::Error::InvalidInput, "a size is negative");
        }
    }
}

fn positioner_of(resource: &XdgPositioner) -> Positioner {
    let positioner = resource.data::<Mutex<Positioner>>();
    positioner.map_or_else(Positioner::default, |positioner| {
        *positioner.lock().unwrap_or_else(PoisonError::into_inner)
    })
}

pub struct PopupData {
    key: Key,
    positioner: Positioner,
}

impl Dispatch<XdgSurface, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        client: &Client,
        resource: &XdgSurface,
        request: xdg_surface::Request,
        key: &Key,
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let has_kind = |desktop: &Self| {
            let shell = desktop.shells.get(key);
            shell.is_none_or(|shell| !matches!(shell.kind, Kind::None))
        };
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let window = data.init(id, *key);
                if has_kind(desktop) || !desktop.give_role(*key, Role::Window) {
                    let error = xdg_surface::Error::AlreadyConstructed;
                    resource.post_error(error, "it has a role already");
                    return;
                }
                if let Some(shell) = desktop.shells.get_mut(key) {
                    shell.kind = Kind::Window(Window {
                        resource: window,
                        title: String::new(),
                        app: String::new(),
                        decoration: None,
                        has_frame: false,
                        frame_height: desktop.sizes.title,
                        size: Size::Normal,
                        normal: None,
                        wanted: (0, 0),
                        smallest: (0, 0),
                        largest: (0, 0),
                        is_minimized: false,
                        space: 0,
                        tile: Rect::default(),
                        parent: None,
                        anchor: (None, None),
                    });
                }
            }
            xdg_surface::Request::GetPopup {
                id,
                parent,
                positioner,
            } => {
                let positioner = positioner_of(&positioner);
                let popup = data.init(
                    id,
                    PopupData {
                        key: *key,
                        positioner,
                    },
                );
                if has_kind(desktop) || !desktop.give_role(*key, Role::Popup) {
                    let error = xdg_surface::Error::AlreadyConstructed;
                    resource.post_error(error, "it has a role already");
                    return;
                }
                // Panels are no parents of this kind. They say later that it is theirs.
                let is_for_panel = parent.is_none() && Program::is_trusted(client);
                let parent = parent.and_then(|parent| parent.data::<Key>().copied());
                let parent = parent.filter(|parent| {
                    let shell = desktop.shells.get(parent);
                    shell.is_some_and(|it| !matches!(it.kind, Kind::None))
                        && !desktop.is_within(*parent, *key)
                });
                let parent = if is_for_panel { Some(0) } else { parent };
                let (Some(parent), true) = (parent, positioner.is_complete()) else {
                    let error = xdg_surface::Error::NotConstructed;
                    resource.post_error(error, "a menu needs a parent and a place");
                    return;
                };
                if let Some(shell) = desktop.shells.get_mut(key) {
                    shell.kind = Kind::Popup(Popup {
                        resource: popup,
                        parent,
                        has_grab: false,
                    });
                }
            }
            xdg_surface::Request::SetWindowGeometry {
                x,
                y,
                width,
                height,
            } => {
                if width < 1 || height < 1 {
                    let error = xdg_surface::Error::InvalidSize;
                    resource.post_error(error, "a window needs a size");
                } else if let Some(shell) = desktop.shells.get_mut(key) {
                    shell.next_geometry = Some(Rect::new(x, y, width, height));
                }
            }
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &XdgSurface, key: &Key) {
        desktop.forget_shell(*key);
    }
}

impl Dispatch<XdgToplevel, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &XdgToplevel,
        request: xdg_toplevel::Request,
        key: &Key,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        /// Nobody can read more, and the rest would be kept for nothing.
        const LONGEST: usize = 256;
        let short = |text: String| text.chars().take(LONGEST).collect::<String>();
        let key = *key;
        let size = desktop.window(key).map(|window| window.size);
        match request {
            xdg_toplevel::Request::Move { .. } => desktop.start_move(key),
            xdg_toplevel::Request::Resize { edges, .. } => {
                let edges = match edges {
                    WEnum::Value(edges) => u32::from(edges),
                    WEnum::Unknown(_) => ResizeEdge::None.into(),
                };
                desktop.start_resize(key, edges);
            }
            xdg_toplevel::Request::SetMaximized => desktop.change_size(key, Size::Maximized),
            xdg_toplevel::Request::SetFullscreen { .. } => {
                desktop.change_size(key, Size::Fullscreen);
            }
            // Only from the state that it names.
            xdg_toplevel::Request::UnsetMaximized if size == Some(Size::Maximized) => {
                desktop.change_size(key, Size::Normal);
            }
            xdg_toplevel::Request::UnsetFullscreen if size == Some(Size::Fullscreen) => {
                desktop.change_size(key, Size::Normal);
            }
            xdg_toplevel::Request::SetMinimized => desktop.minimize(key),
            _ => {
                let is_child = |parent: Key| {
                    let mut next = Some(parent);
                    let mut steps = 0;
                    while let Some(above) = next {
                        if above == key || steps > 64 {
                            return true;
                        }
                        steps += 1;
                        next = desktop.window(above).and_then(|window| window.parent);
                    }
                    false
                };
                let parent = match &request {
                    xdg_toplevel::Request::SetParent { parent } => {
                        let parent = parent.as_ref().and_then(|it| it.data::<Key>().copied());
                        if parent.is_some_and(is_child) {
                            let error = xdg_toplevel::Error::InvalidParent;
                            resource.post_error(error, "a window cannot belong to itself");
                            return;
                        }
                        parent
                    }
                    _ => None,
                };
                let Some(window) = desktop.window_mut(key) else {
                    return;
                };
                match request {
                    xdg_toplevel::Request::SetParent { .. } => window.parent = parent,
                    xdg_toplevel::Request::SetTitle { title } => {
                        window.title = short(title);
                        desktop.wants_frame = true;
                    }
                    xdg_toplevel::Request::SetAppId { app_id } => window.app = short(app_id),
                    xdg_toplevel::Request::SetMinSize { width, height } => {
                        window.smallest = (width.max(0), height.max(0));
                    }
                    xdg_toplevel::Request::SetMaxSize { width, height } => {
                        window.largest = (width.max(0), height.max(0));
                    }
                    _ => {}
                }
                desktop.wants_frame = true;
            }
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &XdgToplevel, key: &Key) {
        desktop.hide_shell(*key);
        if let Some(shell) = desktop.shells.get_mut(key) {
            shell.kind = Kind::None;
        }
    }
}

impl Dispatch<XdgPopup, PopupData> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &XdgPopup,
        request: xdg_popup::Request,
        data: &PopupData,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        match request {
            xdg_popup::Request::Grab { .. } => {
                let shell = desktop.shells.get_mut(&data.key);
                if let Some(Kind::Popup(popup)) = shell.map(|shell| &mut shell.kind) {
                    popup.has_grab = true;
                }
            }
            xdg_popup::Request::Reposition { positioner, token } => {
                let positioner = positioner_of(&positioner);
                if positioner.is_complete() {
                    desktop.configure_popup(data.key, Some((positioner, token)));
                }
            }
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &XdgPopup, data: &PopupData) {
        desktop.hide_shell(data.key);
        if let Some(shell) = desktop.shells.get_mut(&data.key) {
            shell.kind = Kind::None;
        }
    }
}

impl Dispatch<ZxdgDecorationManagerV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &ZxdgDecorationManagerV1,
        request: zxdg_decoration_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        if let zxdg_decoration_manager_v1::Request::GetToplevelDecoration { id, toplevel } = request
        {
            let key = toplevel.data::<Key>().copied().unwrap_or(0);
            let decoration = data.init(id, key);
            if let Some(window) = desktop.window_mut(key) {
                window.decoration = Some(decoration);
            }
            desktop.set_frame(key, true);
        }
    }
}

impl Desktop {
    /// Who asks for a frame gets it, and all windows look the same.
    fn set_frame(&mut self, key: Key, has_frame: bool) {
        let Some(window) = self.window_mut(key) else {
            return;
        };
        window.has_frame = has_frame;
        if let Some(decoration) = &window.decoration {
            let mode = if has_frame {
                Mode::ServerSide
            } else {
                Mode::ClientSide
            };
            decoration.configure(mode);
        }
        if self
            .shells
            .get(&key)
            .is_some_and(|shell| shell.is_configured)
        {
            self.configure(key);
        }
        self.wants_frame = true;
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &ZxdgToplevelDecorationV1,
        request: zxdg_toplevel_decoration_v1::Request,
        key: &Key,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        match request {
            zxdg_toplevel_decoration_v1::Request::SetMode { mode } => {
                desktop.set_frame(*key, mode != WEnum::Value(Mode::ClientSide));
            }
            zxdg_toplevel_decoration_v1::Request::UnsetMode => desktop.set_frame(*key, true),
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, _: &ZxdgToplevelDecorationV1, key: &Key) {
        if let Some(window) = desktop.window_mut(*key) {
            window.decoration = None;
            window.has_frame = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu(anchor: Anchor, gravity: Gravity, adjustment: ConstraintAdjustment) -> Positioner {
        Positioner {
            size: (100, 200),
            around: Rect::new(10, 20, 50, 30),
            anchor,
            gravity,
            adjustment,
            offset: Point::new(0, 2),
        }
    }

    #[test]
    fn menus_open_below_their_button() {
        let none = ConstraintAdjustment::empty();
        let menu = menu(Anchor::BottomLeft, Gravity::BottomRight, none);
        let place = menu.place(Point::new(100, 100), (1000, 800));
        assert_eq!(place, Rect::new(110, 152, 100, 200));
        let centered = Positioner {
            anchor: Anchor::None,
            gravity: Gravity::None,
            ..menu
        };
        assert_eq!(
            centered.place(Point::default(), (1000, 800)),
            Rect::new(-15, -63, 100, 200)
        );
    }

    #[test]
    fn menus_stay_on_the_screen() {
        let flip = ConstraintAdjustment::FlipY | ConstraintAdjustment::SlideX;
        let menu = menu(Anchor::BottomLeft, Gravity::BottomRight, flip);
        // There is no space below, and too little on the right.
        let place = menu.place(Point::new(900, 700), (1000, 800));
        assert_eq!(place, Rect::new(900, 518, 100, 200));
        // Neither below nor above: it stays, because it may not slide there.
        assert_eq!(menu.place(Point::new(0, 50), (1000, 200)).y, 102);
        let shrinks = Positioner {
            adjustment: ConstraintAdjustment::ResizeY,
            ..menu
        };
        let place = shrinks.place(Point::new(0, 50), (1000, 200));
        assert_eq!((place.y, place.height), (102, 98));
    }
}
