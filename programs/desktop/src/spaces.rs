//! Workspaces, windows that share the screen by themselves, and what shortcuts do.
//!
//! Which windows share a workspace, and where each one goes, is worked out anew whenever something
//! may have changed. So nothing that opens, closes, or moves a window has to think of it.

use ristux_keyboard::Layout;
use ristux_settings::shortcuts::{Action, Combination, Key as Pressed, MOST_WORKSPACES};

use crate::{
    desktop::{Desktop, Shot},
    geometry::{Point, Rect},
    shell::Size,
    surfaces::Key,
};

/// How much of the width the first window gets at the start, and what one step changes.
const SHARE: f32 = 0.5;
const SHARE_STEP: f32 = 0.05;
/// How much a window grows on each side.
const GROWTH: i32 = 24;
pub const MOST_ZOOM: i32 = 8;

pub struct Spaces {
    /// From 0.
    pub current: usize,
    /// Whether the windows there share it, if the user has said so for this one.
    is_tiled: [Option<bool>; MOST_WORKSPACES],
    share: [f32; MOST_WORKSPACES],
    /// All windows, in the order in which they share.
    order: Vec<Key>,
}

impl Default for Spaces {
    fn default() -> Self {
        Self {
            current: 0,
            is_tiled: [None; MOST_WORKSPACES],
            share: [SHARE; MOST_WORKSPACES],
            order: Vec::new(),
        }
    }
}

/// The first window has the left side, and the others are below each other on the right.
fn tiles(count: usize, work: Rect, gap: i32, share: f32) -> Vec<Rect> {
    let inner = Rect::new(
        work.x + gap,
        work.y + gap,
        work.width - 2 * gap,
        work.height - 2 * gap,
    );
    if count < 2 {
        return vec![inner; count];
    }
    let left = ((inner.width - gap) as f32 * share) as i32;
    let mut areas = vec![Rect::new(inner.x, inner.y, left, inner.height)];
    let rest = count as i32 - 1;
    let start = |index: i32| inner.y + (inner.height + gap) * index / rest;
    areas.extend((0..rest).map(|index| {
        Rect::new(
            inner.x + left + gap,
            start(index),
            inner.width - gap - left,
            start(index + 1) - gap - start(index),
        )
    }));
    areas
}

/// The combinations that a key may stand for, the best one first. On keyboards without Latin
/// letters, or with signs instead of digits, it also has the meaning that it has on others.
fn combinations(layout: Layout, modifiers: u32, code: u16) -> Vec<Combination> {
    let Ok(modifiers) = u8::try_from(modifiers) else {
        return Vec::new();
    };
    let code = match code {
        // The number that old keyboards have for `Print` with Alt, and the second Enter.
        84 => 99,
        96 => 28,
        code => code,
    };
    let mut keys = vec![Pressed::Number(code)];
    if let Some(scancode) = u8::try_from(code).ok().filter(|code| *code <= 88) {
        let typed = |layout: Layout| {
            let character = layout.key(scancode)[0];
            let character = character.to_lowercase().next().unwrap_or(character);
            (!character.is_control()).then_some(character)
        };
        let own = typed(layout);
        let is_latin = own.is_some_and(|character| character.is_ascii_alphanumeric());
        keys.extend(own.map(Pressed::Character));
        if !is_latin {
            keys.extend(typed(Layout::US).map(Pressed::Character));
        }
    }
    let keys = keys.into_iter();
    keys.map(|key| Combination { modifiers, key }).collect()
}

impl Desktop {
    fn is_tiled(&self, space: usize) -> bool {
        self.spaces.is_tiled[space].unwrap_or(self.settings.is_tiled)
    }

    /// Whether a window can be seen when its workspace is.
    pub fn is_visible(&self, key: Key) -> bool {
        let window = self.window(key);
        window.is_some_and(|it| !it.is_minimized && it.space == self.spaces.current)
    }

    /// Whether a window shares its workspace with others when it is not large. Dialogs and windows
    /// with a fixed size stay above.
    pub fn is_tile(&self, key: Key) -> bool {
        let is_moved = self.moved_window() == Some(key);
        let window = self.window(key).filter(|_| !is_moved);
        window.is_some_and(|it| self.is_tiled(it.space) && it.can_be_tile())
    }

    fn tiles_of(&self, space: usize) -> Vec<Key> {
        let is_there = |key: &Key| {
            self.window(*key).is_some_and(|it| {
                let is_large = matches!(it.size, Size::Maximized | Size::Fullscreen);
                it.space == space && !it.is_minimized && !is_large
            })
        };
        let keys = self.spaces.order.iter().copied();
        keys.filter(|key| is_there(key) && self.is_tile(*key))
            .collect()
    }

    /// Gives all windows that share a workspace their places.
    pub fn arrange_tiles(&mut self) {
        let stack = &self.stack;
        self.spaces.order.retain(|key| stack.contains(key));
        for key in stack {
            if !self.spaces.order.contains(key) {
                self.spaces.order.push(*key);
            }
        }
        for space in 0..MOST_WORKSPACES {
            let keys = self.tiles_of(space);
            let share = self.spaces.share[space];
            let areas = tiles(keys.len(), self.work, self.settings.gap, share);
            for (key, area) in keys.into_iter().zip(areas) {
                let Some(window) = self.window_mut(key) else {
                    continue;
                };
                let is_new = window.size != Size::Tiled;
                if std::mem::replace(&mut window.tile, area) == area && !is_new {
                    continue;
                }
                if is_new {
                    self.change_size(key, Size::Tiled);
                } else {
                    self.place_again(key);
                }
                self.wants_frame = true;
            }
        }
        for key in self.stack.clone() {
            let is_tiled = self.window(key).is_some_and(|it| it.size == Size::Tiled);
            if is_tiled && !self.is_tile(key) {
                self.change_size(key, Size::Normal);
            }
        }
    }

    /// The other tile that is below the pointer, while a window is moved over it.
    pub fn tile_below_pointer(&self, moved: Key) -> Option<(Key, Rect)> {
        let place = self.pointer.place();
        let keys = self.tiles_of(self.spaces.current).into_iter();
        let mut tiles = keys.filter_map(|key| Some((key, self.window(key)?.tile)));
        tiles.find(|(key, tile)| *key != moved && tile.contains(place))
    }

    /// A window that was moved with the mouse gets its place between the others.
    pub fn drop_tile(&mut self, key: Key) {
        let Some((other, tile)) = self.tile_below_pointer(key) else {
            return;
        };
        let is_first = self.tiles_of(self.spaces.current).first() == Some(&other);
        let is_behind = !is_first && self.pointer.place().y > tile.y + tile.height / 2;
        let order = &mut self.spaces.order;
        order.retain(|it| *it != key);
        if let Some(at) = order.iter().position(|it| *it == other) {
            order.insert(at + usize::from(is_behind), key);
        }
    }

    /// Exchanges a window with the one before or behind it.
    fn move_tile(&mut self, key: Key, is_back: bool) {
        let keys = self.tiles_of(self.spaces.current);
        let Some(at) = keys.iter().position(|it| *it == key) else {
            return;
        };
        let other = if is_back {
            at.checked_sub(1)
        } else {
            Some(at + 1)
        };
        let Some(other) = other.and_then(|at| keys.get(at)) else {
            return;
        };
        for it in &mut self.spaces.order {
            if *it == key {
                *it = *other;
            } else if *it == *other {
                *it = key;
            }
        }
    }

    /// Settings are new: workspaces may be gone, and windows share them or not.
    pub fn apply_space_settings(&mut self, was_tiled: bool) {
        if was_tiled != self.settings.is_tiled {
            self.spaces.is_tiled = [None; MOST_WORKSPACES];
        }
        let last = self.settings.workspaces - 1;
        for key in self.stack.clone() {
            if let Some(window) = self.window_mut(key) {
                window.space = window.space.min(last);
            }
        }
        self.show_space(self.spaces.current.min(last));
    }

    pub fn show_space(&mut self, space: usize) {
        if space >= self.settings.workspaces || space == self.spaces.current || self.is_locked {
            return;
        }
        self.close_popups(None);
        match self.moved_window() {
            // The window that the mouse holds comes along.
            Some(key) => self.put_on_space(key, space),
            None => self.let_go(),
        }
        self.spaces.current = space;
        self.give_keys_back();
        self.wants_frame = true;
    }

    /// Moves a window together with its dialogs, or with the one that it belongs to.
    fn put_on_space(&mut self, key: Key, space: usize) {
        let mut first = key;
        // This ends, because no window belongs to itself.
        while let Some(parent) = self.window(first).and_then(|it| it.parent) {
            first = parent;
        }
        for key in self.family(first) {
            if let Some(window) = self.window_mut(key) {
                window.space = space;
            }
        }
    }

    /// Takes the window that has the keyboard to another workspace.
    fn take_along(&mut self, space: usize) {
        if space >= self.settings.workspaces {
            return;
        }
        let Some(key) = self.keyboard_window() else {
            return;
        };
        self.put_on_space(key, space);
        self.show_space(space);
        self.activate(key);
    }

    /// The workspace before or behind this one. It ends at the last one.
    fn neighbour(&self, is_back: bool) -> usize {
        if is_back {
            self.spaces.current.saturating_sub(1)
        } else {
            self.spaces.current + 1
        }
    }

    fn zoom(&mut self, by: i32) {
        let zoom = (self.zoom + by).clamp(1, MOST_ZOOM);
        if zoom != self.zoom {
            self.zoom = zoom;
            self.draw_all();
        }
    }

    /// Does what a combination of keys stands for, and returns whether it does.
    pub fn shortcut(&mut self, code: u16) -> bool {
        let layout = Layout::from_name(self.keyboard.layout()).unwrap_or(Layout::US);
        let combinations = combinations(layout, self.keyboard.pressed(), code);
        let shortcuts = &self.settings.shortcuts;
        let action = combinations.iter().find_map(|it| shortcuts.get(it));
        let action = action.cloned().unwrap_or(Action::None);
        let may_look = matches!(action, Action::ZoomIn | Action::ZoomOut);
        if self.is_locked && !may_look {
            return false;
        }
        let active = self.keyboard_window();
        match action {
            Action::None => return false,
            Action::Close => {
                if let Some(window) = active.and_then(|key| self.window(key)) {
                    window.close();
                }
            }
            // The one that was in front longest ago comes next.
            Action::NextWindow => {
                self.close_popups(None);
                let is_here = |key: &&Key| {
                    let window = self.window(**key);
                    window.is_some_and(|it| it.space == self.spaces.current)
                };
                if let Some(next) = self.stack.iter().find(is_here).copied() {
                    self.activate(next);
                }
            }
            Action::Left | Action::Right | Action::Up | Action::Down => {
                self.close_popups(None);
                if let Some(key) = active {
                    self.arrange(key, &action);
                }
            }
            Action::Tile => {
                let space = self.spaces.current;
                self.spaces.is_tiled[space] = Some(!self.is_tiled(space));
            }
            Action::Workspace(number) => self.show_space(number - 1),
            Action::MoveTo(number) => self.take_along(number - 1),
            Action::PreviousWorkspace => self.show_space(self.neighbour(true)),
            Action::NextWorkspace => self.show_space(self.neighbour(false)),
            Action::MoveToPrevious => self.take_along(self.neighbour(true)),
            Action::MoveToNext => self.take_along(self.neighbour(false)),
            Action::Larger => self.grow(active, 1),
            Action::Smaller => self.grow(active, -1),
            Action::ZoomIn => self.zoom(1),
            Action::ZoomOut => self.zoom(-1),
            Action::Lock => self.wants_lock = true,
            Action::LogOut => self.is_over = true,
            Action::Terminal => self.wants_terminal = true,
            Action::Screenshot => self.wants_shot = Some(Shot::Part),
            Action::ScreenshotAll => self.wants_shot = Some(Shot::Screen),
            Action::ScreenshotWindow => self.wants_shot = Some(Shot::Window),
            Action::Run(command) => self.wants_commands.push(command),
        }
        true
    }

    /// The way back takes a window to its own size first. Windows that share the screen change
    /// places instead.
    fn arrange(&mut self, key: Key, action: &Action) {
        let Some(size) = self.window(key).map(|window| window.size) else {
            return;
        };
        let size = match (action, size) {
            (Action::Up, Size::Tiled) => return self.move_tile(key, true),
            (Action::Left, Size::Tiled) => return self.move_tile(key, true),
            (Action::Right | Action::Down, Size::Tiled) => return self.move_tile(key, false),
            (Action::Down, Size::Normal) => return self.minimize(key),
            (Action::Down, _)
            | (Action::Left, Size::RightHalf)
            | (Action::Right, Size::LeftHalf) => Size::Normal,
            (Action::Left, _) => Size::LeftHalf,
            (Action::Right, _) => Size::RightHalf,
            _ => Size::Maximized,
        };
        self.change_size(key, size);
    }

    /// Makes a window larger or smaller around its middle, or the first one of those that share
    /// the screen.
    fn grow(&mut self, key: Option<Key>, by: i32) {
        let Some((key, size)) = key.and_then(|key| Some((key, self.window(key)?.size))) else {
            return;
        };
        match size {
            Size::Tiled => {
                let space = self.spaces.current;
                let is_first = self.tiles_of(space).first() == Some(&key);
                let by = if is_first { by } else { -by } as f32;
                let share = &mut self.spaces.share[space];
                *share = (*share + by * SHARE_STEP).clamp(0.2, 0.8);
            }
            Size::Normal => {
                let area = self.area(key);
                let wanted = (area.width + 2 * by * GROWTH, area.height + 2 * by * GROWTH);
                let wanted = self.window(key).map_or(wanted, |it| it.limit(wanted));
                let way = Point::new((area.width - wanted.0) / 2, (area.height - wanted.1) / 2);
                if let Some(shell) = self.shells.get_mut(&key) {
                    shell.place = shell.place + way;
                }
                self.resize(key, wanted);
                self.wants_frame = true;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ristux_settings::shortcuts::{SHIFT, SUPER, usual};

    #[test]
    fn tiles_fill_the_room() {
        let work = Rect::new(0, 40, 1000, 700);
        assert!(tiles(0, work, 8, 0.5).is_empty());
        assert_eq!(tiles(1, work, 0, 0.5), [work]);
        let areas = tiles(4, work, 10, 0.5);
        assert_eq!(areas[0], Rect::new(10, 50, 485, 680));
        assert_eq!((areas[1].x, areas[1].right()), (505, 990));
        assert_eq!((areas[1].y, areas[3].bottom()), (50, 730));
        for pair in areas[1..].windows(2) {
            assert_eq!(pair[1].y - pair[0].bottom(), 10);
        }
    }

    #[test]
    fn keys_mean_the_same_on_all_keyboards() {
        let shortcuts = usual();
        let action = |layout: &str, modifiers: u8, code: u16| {
            let layout = Layout::from_name(layout).unwrap();
            let keys = combinations(layout, modifiers.into(), code);
            keys.iter().find_map(|it| shortcuts.get(it)).cloned()
        };
        // The key right of Tab closes a window, but not where it types an A.
        assert_eq!(action("us", SUPER, 16), Some(Action::Close));
        assert_eq!(action("fr", SUPER, 16), None);
        assert_eq!(action("fr", SUPER, 30), Some(Action::Close));
        // Digits, which need Shift in France.
        for layout in ["us", "es", "fr"] {
            assert_eq!(action(layout, SUPER, 4), Some(Action::Workspace(3)));
            assert_eq!(action(layout, SUPER | SHIFT, 4), Some(Action::MoveTo(3)));
        }
        assert_eq!(action("us", 0, 99), Some(Action::Screenshot));
        assert_eq!(action("us", SUPER, 13), Some(Action::ZoomIn));
        assert_eq!(action("de", SUPER, 27), Some(Action::ZoomIn));
        // AltGr types characters.
        assert_eq!(action("us", 128, 16), None);
    }
}
