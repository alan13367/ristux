//! Surfaces that belong to the desktop and not to a window: panels, menus of the desktop, and
//! what is behind all windows. They stay at an edge of the screen, and windows leave room for them.
//!
//! Only programs that the desktop starts itself may have them. Others could cover the screen, take
//! the keyboard, and ask for a password.

use wayland_protocols_wlr::layer_shell::v1::server::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use crate::{
    Program,
    desktop::Desktop,
    geometry::{Point, Rect},
    surfaces::{Key, Role, key_of},
};

/// From the bottom to the top. Windows are between the second and the third one.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Layer {
    Background,
    Bottom,
    Top,
    Overlay,
}

impl Layer {
    fn new(layer: WEnum<zwlr_layer_shell_v1::Layer>) -> Option<Self> {
        use zwlr_layer_shell_v1::Layer as Other;
        Some(match layer {
            WEnum::Value(Other::Background) => Self::Background,
            WEnum::Value(Other::Bottom) => Self::Bottom,
            WEnum::Value(Other::Top) => Self::Top,
            WEnum::Value(Other::Overlay) => Self::Overlay,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Keys {
    #[default]
    Never,
    /// As long as it is there.
    Always,
    /// After a click.
    Wanted,
}

/// Where a panel wants to be.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Wishes {
    layer: Layer,
    /// Zeros are for as much as there is.
    size: (i32, i32),
    at: Anchor,
    /// Top, right, bottom, and left.
    margin: [i32; 4],
    /// How much of the screen is not for windows. A negative number is for what goes below
    /// everything else.
    zone: i32,
    keys: Keys,
}

pub struct Panel {
    resource: ZwlrLayerSurfaceV1,
    now: Wishes,
    next: Wishes,
    pub area: Rect,
    /// Where it goes as soon as its picture has the size for that.
    next_area: Rect,
    /// The size that the program was told.
    told: Option<(i32, i32)>,
    pub is_shown: bool,
    /// It shows what a model does on the screen, which tells the model nothing.
    pub is_of_assistant: bool,
}

impl Wishes {
    fn new(layer: Layer) -> Self {
        Self {
            layer,
            size: (0, 0),
            at: Anchor::empty(),
            margin: [0; 4],
            zone: 0,
            keys: Keys::Never,
        }
    }

    fn is_possible(&self) -> bool {
        let both = |one, other| self.at.contains(one | other);
        (self.size.0 > 0 || both(Anchor::Left, Anchor::Right))
            && (self.size.1 > 0 || both(Anchor::Top, Anchor::Bottom))
    }

    /// The place in a part of the screen.
    fn place(&self, room: Rect) -> Rect {
        let [top, right, bottom, left] = self.margin;
        let axis = |start: i32, len: i32, size: i32, before: Option<i32>, after: Option<i32>| {
            let (first, last) = (
                start + before.unwrap_or(0),
                start + len - after.unwrap_or(0),
            );
            let size = match size {
                0 => (last - first).max(1),
                size => size,
            };
            let place = match (before, after) {
                (Some(_), None) => first,
                (None, Some(_)) => last - size,
                _ => first + (last - first - size) / 2,
            };
            (place, size)
        };
        let margin = |side, margin| self.at.contains(side).then_some(margin);
        let (x, width) = axis(
            room.x,
            room.width,
            self.size.0,
            margin(Anchor::Left, left),
            margin(Anchor::Right, right),
        );
        let (y, height) = axis(
            room.y,
            room.height,
            self.size.1,
            margin(Anchor::Top, top),
            margin(Anchor::Bottom, bottom),
        );
        Rect::new(x, y, width, height)
    }

    /// What is left for windows. Only a panel that has one side to itself takes something.
    fn rest(&self, room: Rect) -> Rect {
        let across = Anchor::Left | Anchor::Right;
        let along = Anchor::Top | Anchor::Bottom;
        let [top, right, bottom, left] = self.margin;
        let mut rest = room;
        let mut side = self.at;
        if side.contains(across) != side.contains(along) {
            side.remove(if side.contains(across) { across } else { along });
        }
        let (most_x, most_y) = (room.width - 1, room.height - 1);
        if side == Anchor::Top {
            let by = (self.zone + top).clamp(0, most_y);
            (rest.y, rest.height) = (room.y + by, room.height - by);
        } else if side == Anchor::Bottom {
            rest.height -= (self.zone + bottom).clamp(0, most_y);
        } else if side == Anchor::Left {
            let by = (self.zone + left).clamp(0, most_x);
            (rest.x, rest.width) = (room.x + by, room.width - by);
        } else if side == Anchor::Right {
            rest.width -= (self.zone + right).clamp(0, most_x);
        }
        rest
    }
}

impl Desktop {
    /// The panels of some layers that can be seen, from the bottom to the top.
    pub fn panels_in(&self, layers: std::ops::RangeInclusive<Layer>) -> Vec<Key> {
        let shown = self.panels.iter().filter(|(_, panel)| panel.is_shown);
        let mut found: Vec<(Layer, Key)> = shown
            .map(|(key, panel)| (panel.now.layer, *key))
            .filter(|(layer, _)| layers.contains(layer))
            .collect();
        // Keys grow, so the last one is on top.
        found.sort_unstable();
        found.into_iter().map(|(_, key)| key).collect()
    }

    /// Gives all panels their places, and windows what is left.
    pub fn arrange_panels(&mut self) {
        let screen = Rect::at(Point::default(), self.size);
        let mut keys: Vec<Key> = self.panels.keys().copied().collect();
        // Those that take room come first, and the first ones are at the edge.
        keys.sort_unstable_by_key(|key| (self.panels[key].now.zone <= 0, *key));
        let mut room = screen;
        let mut news = Vec::new();
        for key in keys {
            let Some(panel) = self.panels.get_mut(&key) else {
                continue;
            };
            if !panel.now.is_possible() {
                continue;
            }
            let room_for_it = if panel.now.zone < 0 { screen } else { room };
            panel.next_area = panel.now.place(room_for_it);
            if panel.now.zone > 0 {
                room = panel.now.rest(room);
            }
            let size = (panel.next_area.width, panel.next_area.height);
            if size == (panel.area.width, panel.area.height) {
                panel.area = panel.next_area;
            }
            if panel.told != Some(size) {
                panel.told = Some(size);
                news.push((key, size));
            }
        }
        for (key, (width, height)) in news {
            let serial = self.new_serial();
            if let Some(panel) = self.panels.get(&key) {
                panel
                    .resource
                    .configure(serial, width as u32, height as u32);
            }
        }
        if self.work != room {
            self.work = room;
            self.fit_large();
        }
        self.wants_frame = true;
    }

    /// The program of a panel has drawn something, or wants another place.
    pub fn panel_has_new_contents(&mut self, key: Key) {
        let picture = self.surfaces.get(&key).and_then(|it| it.picture.clone());
        let Some(panel) = self.panels.get_mut(&key) else {
            return;
        };
        if !panel.next.is_possible() {
            let error = zwlr_layer_surface_v1::Error::InvalidSize;
            let text = "without a size, it has to be at both edges";
            panel.resource.post_error(error, text);
            return;
        }
        let was_shown = panel.is_shown;
        let had_keys = panel.now.keys;
        let is_new = panel.told.is_none() || panel.now != panel.next;
        panel.now = panel.next;
        panel.is_shown = picture.is_some() && panel.told.is_some();
        let (next, now) = (panel.next_area, panel.area);
        if picture.is_some_and(|it| (it.width, it.height) == (next.width, next.height))
            && next != now
        {
            panel.area = next;
            self.wants_frame = true;
        }
        let Some(panel) = self.panels.get(&key) else {
            return;
        };
        let (is_shown, keys) = (panel.is_shown, panel.now.keys);
        if is_new {
            self.arrange_panels();
        }
        let takes_keys = is_shown && keys == Keys::Always;
        if takes_keys && !(was_shown && had_keys == Keys::Always) {
            self.close_popups(None);
            self.focus_keyboard(Some(key));
        } else if was_shown && self.has_keyboard(key) && (!is_shown || keys == Keys::Never) {
            self.give_keys_back();
        }
    }

    /// The keyboard goes back to where the user worked before.
    pub fn give_keys_back(&mut self) {
        let layers = Layer::Top..=Layer::Overlay;
        let wants = |key: &Key| self.panels[key].now.keys == Keys::Always;
        let panel = self.panels_in(layers).into_iter().rev().find(wants);
        if self.is_locked {
            let locker = self.order().pop();
            return self.focus_keyboard(locker);
        }
        match panel.or_else(|| self.uppermost()) {
            Some(next) if self.window(next).is_some() => self.activate(next),
            next => self.focus_keyboard(next),
        }
    }

    /// While this is there, no window gets the keyboard.
    pub fn panel_with_keys(&self) -> Option<Key> {
        let focus = self.keyboard_key()?;
        let panel = self.panels.get(&focus)?;
        (panel.is_shown && panel.now.keys == Keys::Always).then_some(focus)
    }

    /// A click on a panel.
    pub fn click_panel(&mut self, key: Key) {
        let keys = self.panels.get(&key).map(|panel| panel.now.keys);
        if keys == Some(Keys::Wanted) {
            self.focus_keyboard(Some(key));
        }
    }

    pub fn forget_panel(&mut self, key: Key) {
        if self.panels.remove(&key).is_some() {
            if self.has_keyboard(key) {
                self.give_keys_back();
            }
            self.arrange_panels();
        }
    }

    /// Large windows follow when the room for them changes.
    pub fn fit_large(&mut self) {
        for key in self.stack.clone() {
            self.place_again(key);
        }
    }
}

impl GlobalDispatch<ZwlrLayerShellV1, ()> for Desktop {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrLayerShellV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        data.init(resource, ());
    }

    fn can_view(client: Client, (): &()) -> bool {
        Program::is_trusted(&client)
    }
}

impl Dispatch<ZwlrLayerShellV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &ZwlrLayerShellV1,
        request: zwlr_layer_shell_v1::Request,
        (): &(),
        _: &DisplayHandle,
        data: &mut DataInit<Self>,
    ) {
        let zwlr_layer_shell_v1::Request::GetLayerSurface {
            id,
            surface,
            layer,
            namespace,
            ..
        } = request
        else {
            return;
        };
        let key = key_of(&surface);
        let panel = data.init(id, key);
        let Some(layer) = Layer::new(layer) else {
            let error = zwlr_layer_shell_v1::Error::InvalidLayer;
            resource.post_error(error, "there is no such layer");
            return;
        };
        if desktop.panels.contains_key(&key) || !desktop.give_role(key, Role::Panel) {
            let error = zwlr_layer_shell_v1::Error::Role;
            resource.post_error(error, "the surface has another role");
            return;
        }
        let wishes = Wishes::new(layer);
        let panel = Panel {
            resource: panel,
            now: wishes,
            next: wishes,
            area: Rect::default(),
            next_area: Rect::default(),
            told: None,
            is_shown: false,
            is_of_assistant: namespace == "assistant",
        };
        desktop.panels.insert(key, panel);
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &ZwlrLayerSurfaceV1,
        request: zwlr_layer_surface_v1::Request,
        key: &Key,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        use zwlr_layer_surface_v1::Request;
        // More than any screen, so that nothing wraps around.
        const FAR: i32 = 1 << 16;
        let near = |number: i32| number.clamp(-FAR, FAR);
        if let Request::GetPopup { popup } = request {
            desktop.set_popup_parent(&popup, *key);
            return;
        }
        let Some(panel) = desktop.panels.get_mut(key) else {
            return;
        };
        let next = &mut panel.next;
        match request {
            Request::SetSize { width, height } => {
                let size = |size: u32| size.min(FAR as u32) as i32;
                next.size = (size(width), size(height));
            }
            Request::SetAnchor {
                anchor: WEnum::Value(anchor),
            } => next.at = anchor,
            Request::SetExclusiveZone { zone } => next.zone = near(zone),
            Request::SetMargin {
                top,
                right,
                bottom,
                left,
            } => next.margin = [top, right, bottom, left].map(near),
            Request::SetKeyboardInteractivity {
                keyboard_interactivity: WEnum::Value(keys),
            } => {
                next.keys = match keys {
                    KeyboardInteractivity::Exclusive => Keys::Always,
                    KeyboardInteractivity::OnDemand => Keys::Wanted,
                    _ => Keys::Never,
                }
            }
            Request::SetLayer { layer } => match Layer::new(layer) {
                Some(layer) => next.layer = layer,
                None => {
                    let error = zwlr_layer_surface_v1::Error::InvalidSurfaceState;
                    resource.post_error(error, "there is no such layer");
                }
            },
            _ => {}
        }
    }

    fn destroyed(
        desktop: &mut Self,
        _: wayland_server::backend::ClientId,
        _: &ZwlrLayerSurfaceV1,
        key: &Key,
    ) {
        desktop.forget_panel(*key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect::new(0, 0, 1000, 600);

    #[test]
    fn panels_leave_room_for_windows() {
        let mut bar = Wishes::new(Layer::Top);
        bar.size = (0, 40);
        assert!(!bar.is_possible());
        bar.at = Anchor::Bottom | Anchor::Left | Anchor::Right;
        bar.zone = 40;
        assert!(bar.is_possible());
        assert_eq!(bar.place(SCREEN), Rect::new(0, 560, 1000, 40));
        assert_eq!(bar.rest(SCREEN), Rect::new(0, 0, 1000, 560));
        bar.margin = [5, 10, 5, 10];
        assert_eq!(bar.place(SCREEN), Rect::new(10, 555, 980, 40));
        assert_eq!(bar.rest(SCREEN).height, 555);
        bar.at = Anchor::Left;
        bar.size = (50, 100);
        assert_eq!(bar.place(SCREEN), Rect::new(10, 250, 50, 100));
        assert_eq!(bar.rest(SCREEN), Rect::new(50, 0, 950, 600));
        // In a corner, it belongs to no side.
        bar.at = Anchor::Left | Anchor::Top;
        assert_eq!(bar.place(SCREEN), Rect::new(10, 5, 50, 100));
        assert_eq!(bar.rest(SCREEN), SCREEN);
        bar.at = Anchor::Top;
        bar.zone = 5000;
        assert_eq!(bar.rest(SCREEN).height, 1);
    }

    #[test]
    fn without_sides_it_is_in_the_middle() {
        let mut menu = Wishes::new(Layer::Overlay);
        menu.size = (400, 300);
        assert_eq!(menu.place(SCREEN), Rect::new(300, 150, 400, 300));
        menu.at = Anchor::all();
        menu.size = (0, 0);
        assert_eq!(menu.place(SCREEN), SCREEN);
    }
}
