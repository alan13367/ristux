//! All that the compositor knows, and what the screen shows of it.

use std::{
    collections::HashMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ristux_gpu::Device;
use wayland_protocols::{
    ext::workspace::v1::server::ext_workspace_manager_v1::ExtWorkspaceManagerV1,
    wp::{
        cursor_shape::v1::server::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        idle_inhibit::zv1::server::{
            zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
            zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
        },
        linux_dmabuf::zv1::server::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        primary_selection::zv1::server::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    },
    xdg::{
        decoration::zv1::server::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        shell::server::xdg_wm_base::XdgWmBase,
    },
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    backend::GlobalId,
    protocol::{
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_data_device_manager::WlDataDeviceManager,
        wl_output::{self, Mode, Subpixel, Transform, WlOutput},
        wl_seat::WlSeat,
        wl_shm::WlShm,
        wl_subcompositor::WlSubcompositor,
    },
};

use ristux_settings::{Desktop as Settings, ScreenSize};
use wayland_protocols_wlr::{
    foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
    layer_shell::v1::server::zwlr_layer_shell_v1::ZwlrLayerShellV1,
};

use crate::{
    Program,
    clipboard::Clipboard,
    control,
    describers::{Describers, RistuxDescriberV1},
    geometry::{Point, Rect, Region},
    graphics::Graphics,
    input::{Cursor, Keyboard, Pointer, Target},
    lists::Lists,
    pager::Pagers,
    paint::{Content, Item, Painter, Picture},
    panels::{Layer, Panel},
    shell::{Shell, Size},
    spaces::Spaces,
    surfaces::{Key, Surfaces},
    text::{Fonts, Style},
    theme::{self, Colors, Shape, Sizes, Title},
};

/// What an item on the screen is. If it is the same in the next picture, only its new contents
/// have to be drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Identity {
    /// With the number of times that it has changed.
    Background(u32),
    Surface(Key),
    /// That of a window, which is another one when the window is active.
    Shadow(Key, bool),
    /// A title, and how often its look has changed.
    Title(Key, u32),
    /// Where a window goes.
    Goal,
    /// A side of the frame around the screen, and what is written there, while it is used by a
    /// program.
    Frame(usize),
    Sign,
    Pointer(Shape),
}

/// Which picture of the screen the user wants to have.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shot {
    /// A part that is chosen with the mouse.
    Part,
    Screen,
    Window,
}

pub struct Desktop {
    pub display: DisplayHandle,
    pub clipboard: Clipboard,
    pub size: (i32, i32),
    rate: i32,
    /// All sizes that the screen can have.
    pub screen_sizes: Vec<ScreenSize>,
    outputs: Vec<WlOutput>,
    pub surfaces: Surfaces,
    /// For programs that draw with the GPU, and the name of the offer
    pub graphics: Option<Graphics>,
    graphics_offer: Option<GlobalId>,
    pub shells: HashMap<Key, Shell>,
    /// The windows from the bottom to the top, also the minimized ones.
    pub stack: Vec<Key>,
    pub panels: HashMap<Key, Panel>,
    /// The part of the screen that panels leave to windows.
    pub work: Rect,
    pub lists: Lists,
    pub spaces: Spaces,
    pub pagers: Pagers,
    /// How many times larger the part around the pointer is shown.
    pub zoom: i32,
    /// The menus, the last one at the end.
    pub popups: Vec<Key>,
    pub pointer: Pointer,
    pub keyboard: Keyboard,
    /// Something may look different now.
    pub wants_frame: bool,
    /// The user wants to end the session.
    pub settings: Settings,
    colors: Colors,
    pub sizes: Sizes,
    /// For windows that are not active and the one that is, and how far they reach.
    shadows: [(Rc<Picture>, i32); 2],
    /// It changes when its number does.
    background: (u32, Rc<Picture>),
    /// Who can say in words what their windows show.
    pub describers: Describers,
    /// While a program sees or uses the screen: what tells the user, and where that is.
    pub sign: Option<(Rc<Picture>, Rect)>,
    pub is_over: bool,
    /// The user wants a new terminal.
    pub wants_terminal: bool,
    /// Commands for the shell.
    pub wants_commands: Vec<String>,
    /// The user wants the launcher, or no longer.
    pub wants_launcher: bool,
    pub wants_shot: Option<Shot>,
    /// How many parts of the scene belong to the pointer.
    above: usize,
    pub wants_lock: bool,
    /// Only the program that asks for the password can be seen and used.
    pub is_locked: bool,
    /// When the user did something last.
    pub last_input: Instant,
    /// While one of these surfaces is seen, the screen does not lock by itself: films play there.
    pub awake: Vec<(ZwpIdleInhibitorV1, Key)>,
    titles: HashMap<Key, (Title, u32, Rc<Picture>)>,
    pub fonts: Fonts,
    /// What the screen shows.
    last: Vec<(Identity, Rect)>,
    /// Programs that wait until the picture is on the screen.
    waiting: Vec<WlCallback>,
    start: Instant,
    last_key: Key,
    last_serial: u32,
}

impl Desktop {
    /// Lets programs draw with the GPU for the desktop, which has to draw with it, too.
    pub fn offer_graphics(&mut self, device: &Arc<Device>) {
        match Graphics::new(device) {
            Ok(graphics) => {
                let offer = self.display.create_global::<Self, ZwpLinuxDmabufV1, ()>(4, ());
                (self.graphics, self.graphics_offer) = (Some(graphics), Some(offer));
            }
            Err(error) => eprintln!("desktop: programs cannot use the GPU: {error}"),
        }
    }

    pub fn end_graphics(&mut self) {
        self.graphics = None;
        if let Some(offer) = self.graphics_offer.take() {
            self.display.disable_global::<Self>(offer);
        }
    }
}

/// Without its fonts, the desktop still works.
fn load_fonts() -> Fonts {
    let mut fonts = Fonts::default();
    for style in [Style::Plain, Style::Strong] {
        if let Err(error) = fonts.check(style) {
            eprintln!("desktop: no text: {error}");
        }
    }
    fonts
}

impl Desktop {
    pub fn new(display: &DisplayHandle, size: (i32, i32), rate: i32) -> Self {
        display.create_global::<Self, WlCompositor, ()>(5, ());
        display.create_global::<Self, WlSubcompositor, ()>(1, ());
        display.create_global::<Self, WlShm, ()>(1, ());
        display.create_global::<Self, WlOutput, ()>(4, ());
        display.create_global::<Self, ZwlrLayerShellV1, ()>(4, ());
        display.create_global::<Self, ZwlrForeignToplevelManagerV1, ()>(3, ());
        display.create_global::<Self, ExtWorkspaceManagerV1, ()>(1, ());
        display.create_global::<Self, WlSeat, ()>(7, ());
        display.create_global::<Self, RistuxDescriberV1, ()>(1, ());
        display.create_global::<Self, XdgWmBase, ()>(4, ());
        display.create_global::<Self, WpCursorShapeManagerV1, ()>(1, ());
        display.create_global::<Self, ZxdgDecorationManagerV1, ()>(1, ());
        display.create_global::<Self, ZwpIdleInhibitManagerV1, ()>(1, ());
        display.create_global::<Self, WlDataDeviceManager, ()>(3, ());
        display.create_global::<Self, ZwpPrimarySelectionDeviceManagerV1, ()>(1, ());
        Self {
            display: display.clone(),
            clipboard: Clipboard::default(),
            size,
            rate,
            screen_sizes: Vec::new(),
            outputs: Vec::new(),
            surfaces: HashMap::new(),
            graphics: None,
            graphics_offer: None,
            shells: HashMap::new(),
            stack: Vec::new(),
            panels: HashMap::new(),
            work: Rect::at(Point::default(), size),
            lists: Lists::default(),
            spaces: Spaces::default(),
            pagers: Pagers::default(),
            zoom: 1,
            popups: Vec::new(),
            pointer: Pointer::new(size),
            keyboard: Keyboard::new(),
            wants_frame: true,
            settings: Settings::default(),
            colors: Colors::new(true),
            sizes: Sizes::new(&Settings::default()),
            shadows: {
                let settings = Settings::default();
                theme::shadows(&settings, Sizes::new(&settings), &Colors::new(true))
            },
            background: (0, theme::background(&Settings::default(), size)),
            describers: Describers::default(),
            sign: None,
            is_over: false,
            wants_terminal: false,
            wants_commands: Vec::new(),
            wants_launcher: false,
            wants_shot: None,
            above: 0,
            wants_lock: false,
            is_locked: false,
            last_input: Instant::now(),
            awake: Vec::new(),
            titles: HashMap::new(),
            fonts: load_fonts(),
            last: Vec::new(),
            waiting: Vec::new(),
            start: Instant::now(),
            last_key: 0,
            last_serial: 0,
        }
    }

    pub fn new_key(&mut self) -> Key {
        self.last_key += 1;
        self.last_key
    }

    pub fn new_serial(&mut self) -> u32 {
        self.last_serial = self.last_serial.wrapping_add(1);
        self.last_serial
    }

    /// Takes what the user has changed.
    pub fn apply_settings(&mut self, settings: Settings) {
        ristux_language::choose(settings.language.as_deref());
        for problem in &settings.problems {
            eprintln!(
                "desktop: line {} of the settings: {}",
                problem.line, problem.text
            );
        }
        let of_background = |it: &Settings| (it.background.clone(), it.has_lights, it.has_signs, it.accent);
        if of_background(&settings) != of_background(&self.settings) {
            let version = self.background.0.wrapping_add(1);
            self.background = (version, theme::background(&settings, self.size));
        }
        self.colors = Colors::new(settings.is_dark);
        self.sizes = Sizes::new(&settings);
        self.shadows = theme::shadows(&settings, self.sizes, &self.colors);
        if settings.pointer_size != self.settings.pointer_size {
            self.pointer.draw_shapes(settings.pointer_size);
        }
        let mono = settings.terminal_font.as_deref();
        self.fonts.choose(settings.font.as_deref(), mono);
        let was_tiled = self.settings.is_tiled;
        self.settings = settings;
        self.apply_keyboard_settings();
        self.apply_space_settings(was_tiled);
        for key in self.stack.clone() {
            let height = self.sizes.title;
            if let Some(window) = self.window_mut(key) {
                window.frame_height = height;
            }
            self.place_again(key);
        }
        // They are drawn with the new colors, and with new numbers.
        for (look, ..) in self.titles.values_mut() {
            look.width = 0;
        }
        self.draw_all();
    }

    /// Everything finds its place on a screen with another size.
    pub fn use_size(&mut self, size: (i32, i32), rate: i32) {
        (self.size, self.rate) = (size, rate);
        self.close_popups(None);
        self.zoom = 1;
        let version = self.background.0.wrapping_add(1);
        self.background = (version, theme::background(&self.settings, size));
        self.pointer.keep_within(size);
        self.outputs.retain(Resource::is_alive);
        for output in &self.outputs {
            self.describe(output);
        }
        self.arrange_panels();
        // Also those that are as large as the screen, and not as what panels leave.
        self.fit_large();
        self.bring_back();
        self.draw_all();
    }

    fn describe(&self, output: &WlOutput) {
        let (width, height) = self.size;
        let is_now = |it: &ScreenSize| {
            (it.width, it.height, it.rate * 1000) == (width, height, self.rate)
        };
        // The one of now comes last, for programs that only look at that.
        for it in self.screen_sizes.iter().filter(|it| !is_now(it)) {
            output.mode(Mode::empty(), it.width, it.height, it.rate * 1000);
        }
        output.mode(Mode::Current | Mode::Preferred, width, height, self.rate);
        if output.version() >= 2 {
            output.scale(1);
        }
        if output.version() >= 4 {
            output.name(String::from("screen-1"));
        }
        if output.version() >= 2 {
            output.done();
        }
    }

    /// All panels and windows that can be seen, from the bottom to the top.
    pub fn order(&self) -> Vec<Key> {
        if self.is_locked {
            let mut panels = self.panels_in(Layer::Overlay..=Layer::Overlay);
            panels.retain(|key| self.is_of_locker(*key));
            return panels;
        }
        let windows = self.stack.iter().copied();
        let windows = windows.filter(|key| self.is_visible(*key));
        let is_covered = self
            .uppermost()
            .and_then(|key| self.window(key))
            .is_some_and(|window| window.size == Size::Fullscreen);
        let mut order = self.panels_in(Layer::Background..=Layer::Bottom);
        let above = self.panels_in(Layer::Top..=Layer::Top);
        if is_covered {
            order.extend(&above);
        }
        order.extend(windows);
        if !is_covered {
            order.extend(&above);
        }
        order.extend(self.panels_in(Layer::Overlay..=Layer::Overlay));
        order
    }

    pub fn is_of_locker(&self, key: Key) -> bool {
        let client = self.surfaces.get(&key).and_then(|it| it.resource.client());
        client.is_some_and(|client| Program::is_locker(&client))
    }

    /// Hides everything, and takes the keyboard and the mouse away from all programs.
    pub fn lock(&mut self) {
        if self.is_locked {
            return;
        }
        self.close_popups(None);
        self.is_locked = true;
        self.stop_input();
        self.wants_frame = true;
    }

    pub fn unlock(&mut self) {
        self.is_locked = false;
        self.last_input = Instant::now();
        self.give_keys_back();
        self.look_below_pointer();
        self.wants_frame = true;
    }

    /// When the screen locks by itself, if nobody does anything until then.
    pub fn lock_at(&mut self) -> Option<Instant> {
        if self.awake.iter().any(|(_, key)| self.is_seen(*key)) {
            self.last_input = Instant::now();
        }
        let minutes = self.settings.lock_minutes;
        let time = Duration::from_secs(u64::from(minutes) * 60);
        let is_wanted = minutes > 0 && !self.is_locked;
        is_wanted
            .then(|| self.last_input.checked_add(time))
            .flatten()
    }

    /// The whole screen as it is now, but without the pointer.
    pub fn picture(&mut self, painter: &mut dyn Painter) -> Picture {
        let mut scene = self.scene();
        scene.truncate(scene.len() - self.above);
        let items: Vec<Item> = scene.into_iter().map(|(_, item)| item).collect();
        let mut picture = Picture::new(self.size.0, self.size.1);
        let mut all = Region::default();
        all.add(picture.area());
        painter.paint(&mut picture.canvas(), &items, &all);
        picture
    }

    /// The window that the keyboard writes into, with its title, as far as it can be seen.
    pub fn active_area(&self) -> Option<Rect> {
        let key = self.keyboard_window()?;
        let title = self.window(key)?.title_height();
        let area = self.area(key);
        let all = Rect::new(area.x, area.y - title, area.width, area.height + title);
        all.intersection(Rect::new(0, 0, self.size.0, self.size.1))
    }

    /// Nothing that the screen shows now counts any more.
    pub fn draw_all(&mut self) {
        self.last.clear();
        self.wants_frame = true;
    }

    /// All that is on the screen, from the bottom to the top.
    fn scene(&mut self) -> Vec<(Identity, Item)> {
        let (version, picture) = &self.background;
        let item = Item::picture(picture, Point::default());
        let mut scene = vec![(Identity::Background(*version), item)];
        for key in self.order() {
            let title_height = self.window(key).map_or(0, |window| window.title_height());
            let first = scene.len();
            let rounding = if self.is_round(key) { self.sizes.rounding } else { 0 };
            if self.is_round(key) {
                let area = self.area(key);
                let is_active = self.keyboard_window() == Some(key);
                let (picture, size) = &self.shadows[usize::from(is_active)];
                let area = Rect::new(
                    area.x - size,
                    area.y - title_height - size,
                    area.width + 2 * size,
                    area.height + title_height + 2 * size,
                );
                let content = Content::Stretched(Rc::clone(picture));
                scene.push((Identity::Shadow(key, is_active), Item::new(area, content)));
            }
            if title_height > 0 {
                let place = self.area(key).place() - Point::new(0, title_height);
                let (version, picture) = self.title(key);
                scene.push((
                    Identity::Title(key, version),
                    Item::picture(&picture, place),
                ));
            }
            self.add_tree(key, self.origin(key), &mut scene);
            if rounding > 0 {
                let of_window = scene[first..].iter_mut();
                let of_window = of_window.filter(|it| matches!(it.0, Identity::Surface(_)));
                of_window.for_each(|it| it.1.rounded = Some((self.area(key), rounding)));
            }
            for popup in self.popups.iter().copied() {
                if self.root_of(popup) == key {
                    self.add_tree(popup, self.origin(popup), &mut scene);
                }
            }
        }
        if let Some(area) = self.goal() {
            let content = Content::Color(theme::see_through(self.settings.accent));
            scene.push((Identity::Goal, Item::new(area, content)));
        }
        let below = scene.len();
        if let Some((picture, area)) = &self.sign {
            const THICK: i32 = 3;
            let (width, height) = self.size;
            let sides = [
                Rect::new(0, 0, width, THICK),
                Rect::new(0, height - THICK, width, THICK),
                Rect::new(0, THICK, THICK, height - 2 * THICK),
                Rect::new(width - THICK, THICK, THICK, height - 2 * THICK),
            ];
            for (number, area) in sides.into_iter().enumerate() {
                let content = Content::Color(control::COLOR);
                scene.push((Identity::Frame(number), Item::new(area, content)));
            }
            scene.push((Identity::Sign, Item::picture(picture, area.place())));
        }
        let place = self.pointer.place();
        if let Some(shape) = self.pointer.shape() {
            let (picture, point) = self.pointer.picture(shape);
            let item = Item::picture(picture, place - *point);
            scene.push((Identity::Pointer(shape), item));
        } else if let Cursor::Surface(key, point) = self.pointer.cursor {
            self.add_tree(key, place - point, &mut scene);
        }
        self.above = scene.len() - below;
        scene
    }

    /// Whether a window has round corners and a shadow. Those that draw their frame themselves have
    /// their own, and the others touch the edges of the screen.
    fn is_round(&self, key: Key) -> bool {
        let has_gap = self.settings.gap > 0;
        self.window(key).is_some_and(|window| {
            let is_free = window.size == Size::Normal || window.size == Size::Tiled && has_gap;
            is_free && window.title_height() > 0
        })
    }

    fn add_tree(&self, key: Key, place: Point, scene: &mut Vec<(Identity, Item)>) {
        for (key, place) in self.tree(key, place) {
            if let Some(picture) = &self.surfaces[&key].picture {
                scene.push((Identity::Surface(key), Item::picture(picture, place)));
            }
        }
    }

    /// The title of a window, which is only drawn again if it changes.
    fn title(&mut self, key: Key) -> (u32, Rc<Picture>) {
        let hovered = match self.pointer.target {
            Target::Button(other, button) if other == key => Some(button),
            _ => None,
        };
        let look = Title {
            text: self
                .window(key)
                .map_or_else(String::new, |it| it.title.clone()),
            width: self.area(key).width,
            is_active: self.keyboard_window() == Some(key),
            is_maximized: self
                .window(key)
                .is_some_and(|it| it.size == Size::Maximized),
            is_round: self.is_round(key),
            hovered,
        };
        let last = self.titles.get(&key);
        if let Some((_, version, picture)) = last.filter(|(last, ..)| *last == look) {
            return (*version, Rc::clone(picture));
        }
        let version = last.map_or(0, |(_, version, _)| version.wrapping_add(1));
        let picture = theme::title(&look, self.sizes, &self.colors, &mut self.fonts);
        self.titles
            .insert(key, (look, version, Rc::clone(&picture)));
        (version, picture)
    }

    /// What is on the screen now, from the bottom to the top, and which parts of it are new. Returns
    /// nothing if there is nothing to show and nobody waits for it.
    pub fn next_picture(&mut self, screen: Rect) -> Option<(Vec<Item>, Region)> {
        self.wants_frame = false;
        self.look_below_pointer();
        self.titles.retain(|key, _| self.shells.contains_key(key));
        let scene = self.scene();
        let now: Vec<(Identity, Rect)> = scene.iter().map(|(id, item)| (*id, item.area)).collect();
        let mut damage = changes(&self.last, &now);
        self.last = now;
        let mut callbacks = Vec::new();
        for (id, item) in &scene {
            let Identity::Surface(key) = id else {
                continue;
            };
            if let Some(surface) = self.surfaces.get_mut(key) {
                let parts = surface.damage.drain(..);
                parts.for_each(|part| damage.add(part.moved(item.area.place())));
                callbacks.append(&mut surface.callbacks);
            }
        }
        damage.clip(screen);
        if damage.is_empty() && callbacks.is_empty() {
            return None;
        }
        let items: Vec<Item> = scene.into_iter().map(|(_, item)| item).collect();
        self.waiting.append(&mut callbacks);
        Some((items, damage))
    }

    /// The last picture is on the screen, so programs may draw the next one.
    pub fn is_shown(&mut self) {
        let time = self.start.elapsed().as_millis() as u32;
        self.waiting
            .drain(..)
            .for_each(|callback| callback.done(time));
    }
}

/// What has to be drawn because something came, went, moved, or is above something else now.
fn changes(before: &[(Identity, Rect)], now: &[(Identity, Rect)]) -> Region {
    let mut damage = Region::default();
    for item in before.iter().filter(|item| !now.contains(item)) {
        damage.add(item.1);
    }
    for item in now.iter().filter(|item| !before.contains(item)) {
        damage.add(item.1);
    }
    let old = before.iter().filter(|item| now.contains(item));
    let new = now.iter().filter(|item| before.contains(item));
    for (old, new) in old.zip(new) {
        if old != new {
            damage.add(old.1);
            damage.add(new.1);
        }
    }
    damage
}

impl GlobalDispatch<WlOutput, ()> for Desktop {
    fn bind(
        desktop: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<WlOutput>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let output = data.init(resource, ());
        let (maker, model) = (String::from("unknown"), String::from("unknown"));
        output.geometry(
            0,
            0,
            0,
            0,
            Subpixel::Unknown,
            maker,
            model,
            Transform::Normal,
        );
        desktop.describe(&output);
        desktop.outputs.push(output);
    }
}

impl Dispatch<WlOutput, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlOutput,
        _: wl_output::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_changes_is_drawn() {
        let background = (Identity::Background(0), Rect::new(0, 0, 1000, 1000));
        let one = (Identity::Surface(1), Rect::new(0, 0, 10, 10));
        let two = (Identity::Surface(2), Rect::new(20, 0, 10, 10));
        let moved = (Identity::Surface(2), Rect::new(30, 0, 10, 10));
        assert!(changes(&[background, one, two], &[background, one, two]).is_empty());
        assert_eq!(
            changes(&[background, one, two], &[background, one, moved]).pixels(),
            200
        );
        assert_eq!(
            changes(&[background, one, two], &[background, one]).pixels(),
            100
        );
        assert_eq!(
            changes(&[background, one, two], &[background, two, one]).pixels(),
            200
        );
        assert_eq!(changes(&[], &[background, one]).pixels(), 1_000_000);
    }
}
