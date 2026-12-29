//! A window on the desktop: what it shows, what the user does there, and the clipboard.
//!
//! A program draws into `Window::picture` when `Window::can_show`, and says with `Window::show`
//! what has changed. It takes what the user does from `Window::next_event`, and waits for more, or
//! for files of its own, with `Window::wait`.

mod clipboard;
mod describer;
mod events;
pub mod files;
mod inlay;
mod others;
mod system;

use std::{
    collections::VecDeque,
    error::Error,
    fs::File,
    io::{self, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::FileExt,
    },
    path::PathBuf,
    time::{Duration, Instant},
};

use ristux_drawing::{
    geometry::{Rect, Region},
    paint::Picture,
};
pub use ristux_keyboard::Typed;
use wayland_client::{
    Connection, DispatchError, EventQueue, QueueHandle,
    backend::{ReadEventsGuard, WaylandError},
    protocol::{
        wl_buffer::WlBuffer,
        wl_compositor::WlCompositor,
        wl_data_device_manager::WlDataDeviceManager,
        wl_output::WlOutput,
        wl_registry::WlRegistry,
        wl_seat::WlSeat,
        wl_shm::{Format, WlShm},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::workspace::v1::client::ext_workspace_manager_v1::ExtWorkspaceManagerV1;
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        idle_inhibit::zv1::client::{
            zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
            zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
        },
        primary_selection::zv1::client::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
    },
    xdg::{
        decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        shell::client::{
            xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, xdg_wm_base::XdgWmBase,
        },
    },
};
use wayland_protocols_wlr::{
    foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1,
    layer_shell::v1::client::{
        zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    },
};

pub use clipboard::{Dropped, Selection, Things, Wish};
pub use describer::Description;
use describer::RistuxDescriberV1;
use events::State;
pub use inlay::{Inlay, Shown};
pub use others::{Action, Other, Workspace};
pub use system::Watch;
pub use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

/// The keys that are held while something happens.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Held {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub logo: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Key {
    /// The number that Linux gives it.
    pub code: u16,
    /// What it types without any other key, or a space.
    pub sign: char,
    /// What it types now, as a terminal sends it.
    pub typed: Typed,
    pub held: Held,
    /// It is still held.
    pub is_repeated: bool,
}

pub const LEFT_BUTTON: u32 = 0x110;
pub const RIGHT_BUTTON: u32 = 0x111;
pub const MIDDLE_BUTTON: u32 = 0x112;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Move,
    Leave,
    /// With the number of the click, when there are several quickly after each other.
    Press(u32, u32),
    Release(u32),
    /// How many steps down, or up if it is negative.
    Wheel(i32),
}

#[derive(Clone, Debug)]
pub enum Event {
    /// The window has another size, and an empty picture.
    Resized,
    /// The user wants it to close.
    Close,
    /// The keyboard writes into this window, or no longer does.
    Focus(bool),
    Key(Key),
    /// With the place in the window, and the keys that are held.
    Pointer(Pointer, (f64, f64), Held),
    /// What `Window::paste` has asked for.
    Pasted(Vec<u8>),
    /// The user pulls something over this place of the window, and may let it go there. The program
    /// says with `Window::wish` what it would do. The other value tells whether it is files.
    Above((f64, f64), bool),
    /// What was pulled is no longer above the window.
    Gone,
    Dropped(Dropped),
    /// There is something new about the windows of others.
    Others,
    /// Somebody has copied something else, so what `Window::copy_png` offered is not needed.
    Replaced,
    /// Somebody wants to know in words what the window shows. `Window::describe` answers.
    Asked(u32),
}

pub struct Options<'a> {
    pub title: &'a str,
    /// The name of the program, by which the desktop knows it.
    pub name: &'a str,
    pub size: (i32, i32),
    pub smallest: (i32, i32),
}

/// Something of the desktop itself, at an edge of the screen or in its middle. Only programs that
/// the desktop starts may have it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub layer: Layer,
    /// Zeros are for as much as there is between two sides.
    pub size: (i32, i32),
    /// The edges that it touches: top, right, bottom, and left.
    pub sides: [bool; 4],
    /// The distances from these edges, in the same order.
    pub margin: [i32; 4],
    /// How much room windows leave for it.
    pub room: i32,
    pub keys: Keys,
}

pub use zwlr_layer_shell_v1::Layer;

/// When something of the desktop gets the keyboard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Keys {
    #[default]
    Never,
    /// As long as it is there.
    Always,
    /// After a click.
    AfterClick,
}

enum Role {
    Window(XdgSurface, XdgToplevel),
    Panel(ZwlrLayerSurfaceV1),
}

fn apply_place(panel: &ZwlrLayerSurfaceV1, place: &Place) {
    let mut at = Anchor::empty();
    let sides = [Anchor::Top, Anchor::Right, Anchor::Bottom, Anchor::Left];
    for (side, _) in sides.into_iter().zip(place.sides).filter(|it| it.1) {
        at |= side;
    }
    panel.set_size(place.size.0 as u32, place.size.1 as u32);
    panel.set_anchor(at);
    let [top, right, bottom, left] = place.margin;
    panel.set_margin(top, right, bottom, left);
    panel.set_exclusive_zone(place.room);
    panel.set_keyboard_interactivity(match place.keys {
        Keys::Never => KeyboardInteractivity::None,
        Keys::Always => KeyboardInteractivity::Exclusive,
        Keys::AfterClick => KeyboardInteractivity::OnDemand,
    });
}

/// Memory that the desktop reads.
struct Buffer {
    file: File,
    buffer: WlBuffer,
    /// What has changed since it was used.
    missing: Region,
}

pub struct Window {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    surface: WlSurface,
    role: Role,
    seat: WlSeat,
    shm: WlShm,
    /// Parts of the picture are not opaque.
    is_transparent: bool,
    picture: Picture,
    buffers: Vec<Buffer>,
    title: String,
    /// What lets the screen stay on
    awake: Option<ZwpIdleInhibitManagerV1>,
    stays_awake: Option<ZwpIdleInhibitorV1>,
}

/// As many as one that is shown, one that waits, and one to draw into.
const MOST_BUFFERS: usize = 3;

impl Window {
    /// A window with a frame, which the user can move and close.
    pub fn new(options: &Options) -> Result<Self, Box<dyn Error>> {
        Self::open(options.title, options.size, |globals, surface, handle| {
            let shell = globals.shell.get_xdg_surface(surface, handle, ());
            let toplevel = shell.get_toplevel(handle, ());
            toplevel.set_title(options.title.into());
            toplevel.set_app_id(options.name.into());
            toplevel.set_min_size(options.smallest.0, options.smallest.1);
            if let Some(frames) = &globals.frames {
                frames.get_toplevel_decoration(&toplevel, handle, ());
            }
            Ok(Role::Window(shell, toplevel))
        })
    }

    /// A part of the desktop, which may be transparent.
    pub fn new_panel(name: &str, place: &Place) -> Result<Self, Box<dyn Error>> {
        let mut window = Self::open(name, (1, 1), |globals, surface, handle| {
            let panels = globals
                .panels
                .as_ref()
                .ok_or("only the desktop itself can start this")?;
            let layer = place.layer;
            let panel = panels.get_layer_surface(surface, None, layer, name.into(), handle, ());
            apply_place(&panel, place);
            Ok(Role::Panel(panel))
        })?;
        window.is_transparent = true;
        Ok(window)
    }

    fn open(
        title: &str,
        size: (i32, i32),
        give_role: impl FnOnce(
            &Globals,
            &WlSurface,
            &QueueHandle<State>,
        ) -> Result<Role, Box<dyn Error>>,
    ) -> Result<Self, Box<dyn Error>> {
        let connection = Connection::connect_to_env()
            .map_err(|error| format!("there is no desktop to show a window on: {error}"))?;
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut state = State::new(size);
        queue.roundtrip(&mut state)?;
        let find = |name: &str| {
            let globals = &mut state.globals.iter();
            let global = globals.find(|(_, interface, _)| interface == name);
            global.map(|(name, _, version)| (*name, *version))
        };
        let globals = Globals::bind(&registry, &handle, find)?;
        globals.seat.get_keyboard(&handle, ());
        let pointer = globals.seat.get_pointer(&handle, ());
        let shapes = globals.shapes.as_ref();
        state.describer = globals.describer.clone();
        state.shapes = shapes.map(|it| it.get_pointer(&pointer, &handle, ()));
        state.pointer = Some(pointer);
        state.clipboard.connect(
            globals.clipboard.clone(),
            globals.primary.clone(),
            &globals.seat,
            &handle,
        );
        let surface = globals.compositor.create_surface(&handle, ());
        let role = give_role(&globals, &surface, &handle)?;
        surface.commit();
        let mut window = Self {
            connection,
            queue,
            state,
            surface,
            role,
            seat: globals.seat,
            shm: globals.shm,
            is_transparent: false,
            picture: Picture::default(),
            buffers: Vec::new(),
            title: title.into(),
            awake: globals.awake,
            stays_awake: None,
        };
        // The desktop answers with a size, or leaves it to the program.
        while window.state.configured.is_none() {
            window.queue.blocking_dispatch(&mut window.state)?;
        }
        window.apply_size();
        Ok(window)
    }

    pub fn size(&self) -> (i32, i32) {
        (self.picture.width, self.picture.height)
    }

    /// The size of the screen, which is only known after a while.
    pub fn screen(&self) -> (i32, i32) {
        self.state.screen
    }

    pub fn has_focus(&self) -> bool {
        self.state.has_focus
    }

    pub fn set_title(&mut self, title: &str) {
        if self.title != title {
            self.title = title.into();
            if let Role::Window(_, toplevel) = &self.role {
                toplevel.set_title(title.into());
            }
        }
    }

    /// What the pointer looks like in this window.
    pub fn set_shape(&mut self, shape: Shape) {
        self.state.set_shape(shape);
    }

    /// While the user only watches, the pointer is in the way.
    pub fn hide_pointer(&mut self, is_hidden: bool) {
        self.state.hide_pointer(is_hidden);
    }

    /// Lets the screen stay as it is, also when nobody touches anything for a long time.
    pub fn stay_awake(&mut self, is_wanted: bool) {
        if is_wanted == self.stays_awake.is_some() {
            return;
        }
        if let Some(old) = self.stays_awake.take() {
            old.destroy();
        } else if let Some(awake) = &self.awake {
            let handle = self.queue.handle();
            self.stays_awake = Some(awake.create_inhibitor(&self.surface, &handle, ()));
        }
    }

    /// All sizes that the screen can have, with how many pictures in a second. The one that it has
    /// now is the first.
    pub fn screen_sizes(&self) -> &[(i32, i32, i32)] {
        &self.state.screen_sizes
    }

    pub fn is_fullscreen(&self) -> bool {
        self.state.is_fullscreen
    }

    pub fn set_fullscreen(&mut self, is_wanted: bool) {
        let Role::Window(_, toplevel) = &self.role else {
            return;
        };
        match is_wanted {
            true => toplevel.set_fullscreen(None),
            false => toplevel.unset_fullscreen(),
        }
    }

    /// Moves a part of the desktop, or changes its size.
    pub fn set_place(&mut self, place: &Place) {
        if let Role::Panel(panel) = &self.role {
            apply_place(panel, place);
            panel.set_layer(place.layer);
            self.surface.commit();
        }
    }

    /// The windows that a panel shows, the oldest one first.
    pub fn others(&self) -> Vec<Other> {
        self.state.known_others().cloned().collect()
    }

    /// The workspaces that a panel shows, in their order.
    pub fn workspaces(&self) -> Vec<Workspace> {
        self.state.workspaces.clone()
    }

    pub fn show_workspace(&self, workspace: &Workspace) {
        workspace.show(&self.state);
    }

    pub fn act(&self, other: &Other, action: Action) {
        other.act(action, &self.seat);
    }

    /// What the window looks like. Changes are only seen after `show`.
    pub fn picture(&mut self) -> &mut Picture {
        &mut self.picture
    }

    /// The desktop has taken what was shown last. Whoever draws faster only wastes time.
    pub fn can_show(&self) -> bool {
        !self.state.waits_for_frame && self.state.busy.len() < MOST_BUFFERS
    }

    /// Shows the parts that have changed.
    pub fn show(&mut self, changes: &[Rect]) -> io::Result<()> {
        let whole = self.picture.area();
        let mut damage = Region::default();
        for change in changes {
            damage.add(*change);
        }
        damage.clip(whole);
        if damage.is_empty() {
            return Ok(());
        }
        for buffer in &mut self.buffers {
            damage
                .rects()
                .iter()
                .for_each(|rect| buffer.missing.add(*rect));
        }
        let free = |buffer: &Buffer| !self.state.busy.contains(&buffer.buffer);
        let number = match self.buffers.iter().position(free) {
            Some(number) => number,
            None => {
                self.add_buffer()?;
                self.buffers.len() - 1
            }
        };
        let buffer = &mut self.buffers[number];
        copy_rows(&self.picture, &buffer.missing, &buffer.file)?;
        buffer.missing = Region::default();
        self.surface.attach(Some(&buffer.buffer), 0, 0);
        for rect in damage.rects() {
            self.surface
                .damage_buffer(rect.x, rect.y, rect.width, rect.height);
        }
        self.surface.frame(&self.queue.handle(), ());
        self.surface.commit();
        self.state.waits_for_frame = true;
        self.state.busy.push(buffer.buffer.clone());
        Ok(())
    }

    fn add_buffer(&mut self) -> io::Result<()> {
        let (width, height) = self.size();
        let len = width * height * 4;
        let file = system::memory(len as u64)?;
        let handle = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), len, &handle, ());
        let format = match self.is_transparent {
            true => Format::Argb8888,
            false => Format::Xrgb8888,
        };
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &handle, ());
        pool.destroy();
        let mut missing = Region::default();
        missing.add(self.picture.area());
        self.buffers.push(Buffer {
            file,
            buffer,
            missing,
        });
        Ok(())
    }

    /// Takes the size that the desktop has given to the window.
    fn apply_size(&mut self) {
        let Some((serial, size)) = self.state.configured.take() else {
            return;
        };
        match &self.role {
            Role::Window(shell, _) => shell.ack_configure(serial),
            Role::Panel(panel) => panel.ack_configure(serial),
        }
        if size != self.size() {
            self.picture = Picture::new(size.0, size.1);
            self.buffers
                .drain(..)
                .for_each(|buffer| buffer.buffer.destroy());
            self.state.busy.clear();
            // Whatever the desktop still shows has the old size.
            self.state.waits_for_frame = false;
            self.state.events.push_back(Event::Resized);
        }
    }

    pub fn next_event(&mut self) -> Option<Event> {
        self.state.events.pop_front()
    }

    /// Puts text where other programs can take it.
    pub fn copy(&mut self, selection: Selection, text: &str) {
        let handle = self.queue.handle();
        let serial = self.state.serial;
        self.state.clipboard.copy(selection, text, serial, &handle);
    }

    /// Puts a picture there, as the contents of a PNG file. It is gone when this program ends.
    pub fn copy_png(&mut self, png: Vec<u8>) {
        let handle = self.queue.handle();
        let serial = self.state.serial;
        self.state.clipboard.copy_png(png, serial, &handle);
    }

    /// Answers `Event::Asked` with the same number.
    pub fn describe(&mut self, number: u32, description: &Description) -> io::Result<()> {
        let text = description.as_str().as_bytes();
        let mut file = system::memory(0)?;
        file.write_all(text)?;
        if let Some(describer) = &self.state.describer {
            describer.tell(number, file.as_fd(), text.len() as u32);
        }
        Ok(())
    }

    /// Takes the window from the screen, for a program that only stays for others.
    pub fn hide(&mut self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
    }

    /// Asks for the text there, which comes with an event.
    pub fn paste(&mut self, selection: Selection) -> io::Result<()> {
        self.state.clipboard.paste(selection)
    }

    /// Lets the user pull files out of this window, while the button is held that was pressed in it.
    pub fn pull(&mut self, files: &[PathBuf]) {
        let handle = self.queue.handle();
        let serial = self.state.serial;
        let clipboard = &mut self.state.clipboard;
        clipboard.pull(files, &self.surface, serial, &handle);
    }

    /// Says what the program would do with the things that are above the window now.
    pub fn wish(&mut self, wish: Wish) {
        self.state.clipboard.wish(wish);
    }

    /// Waits until something happens in the window or with one of the files, or for some time.
    pub fn wait(&mut self, files: &mut [Watch], timeout: Option<Duration>) -> io::Result<()> {
        self.dispatch()?;
        let guard = self.queue.prepare_read();
        let now = Instant::now();
        // What is here already has to be looked at first.
        let timeout = match (&guard, self.state.events.is_empty()) {
            (Some(_), true) => {
                let repeat = self.state.next_repeat();
                let repeat = repeat.map(|next| next.saturating_duration_since(now));
                timeout.into_iter().chain(repeat).min()
            }
            _ => Some(Duration::ZERO),
        };
        let transfers = self.state.clipboard.files();
        let connection = self.connection.as_fd();
        let mut is_quiet = true;
        if let Some(is_ready) = system::wait(connection, files, &transfers, timeout)? {
            is_quiet = !is_ready.connection;
            if let Some(guard) = guard.filter(|_| is_ready.connection) {
                read(guard)?;
            }
            let events = self.state.clipboard.transfer(&is_ready.transfers);
            self.state.events.extend(events);
        }
        self.dispatch()?;
        // After a busy time, the end of a key may be among what has just come, or behind it.
        if is_quiet {
            self.state.repeat(Instant::now());
        }
        Ok(())
    }

    fn dispatch(&mut self) -> io::Result<()> {
        dispatch(&mut self.queue, &mut self.state)?;
        self.apply_size();
        flush(&self.connection)
    }
}

fn dispatch<T>(queue: &mut EventQueue<T>, state: &mut T) -> io::Result<()> {
    let result = queue.dispatch_pending(state);
    result.map(drop).map_err(|error| match error {
        DispatchError::Backend(error) => plain(error),
        error => io::Error::other(error),
    })
}

fn flush(connection: &Connection) -> io::Result<()> {
    unless_busy(connection.flush())
}

/// Takes what the desktop has sent, for the queues of all threads.
fn read(guard: ReadEventsGuard) -> io::Result<()> {
    unless_busy(guard.read().map(drop))
}

fn unless_busy(result: Result<(), WaylandError>) -> io::Result<()> {
    match result {
        Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        result => result.map_err(plain),
    }
}

fn plain(error: WaylandError) -> io::Error {
    match error {
        WaylandError::Io(error) => error,
        error => io::Error::other(error),
    }
}

/// The desktop has ended, and with it the window. Nobody has to hear of that.
pub fn is_end(error: &(dyn Error + 'static)) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset};
    let error = error.downcast_ref::<io::Error>();
    error.is_some_and(|error| matches!(error.kind(), BrokenPipe | ConnectionReset))
}

/// What the desktop offers.
struct Globals {
    compositor: WlCompositor,
    shm: WlShm,
    shell: XdgWmBase,
    seat: WlSeat,
    clipboard: WlDataDeviceManager,
    primary: Option<ZwpPrimarySelectionDeviceManagerV1>,
    frames: Option<ZxdgDecorationManagerV1>,
    panels: Option<ZwlrLayerShellV1>,
    shapes: Option<WpCursorShapeManagerV1>,
    describer: Option<RistuxDescriberV1>,
    awake: Option<ZwpIdleInhibitManagerV1>,
}

impl Globals {
    fn bind(
        registry: &WlRegistry,
        handle: &QueueHandle<State>,
        find: impl Fn(&str) -> Option<(u32, u32)>,
    ) -> Result<Self, Box<dyn Error>> {
        macro_rules! bind {
            ($name:literal, $most:literal) => {
                find($name)
                    .map(|(name, version)| registry.bind(name, version.min($most), handle, ()))
            };
            ($name:literal, $most:literal, needed) => {
                bind!($name, $most).ok_or(concat!("the desktop has no ", $name))?
            };
        }
        // They tell of the screen and of all windows from now on.
        let _: Option<WlOutput> = bind!("wl_output", 2);
        let _: Option<ExtWorkspaceManagerV1> = bind!("ext_workspace_manager_v1", 1);
        let _: Option<ZwlrForeignToplevelManagerV1> = bind!("zwlr_foreign_toplevel_manager_v1", 3);
        Ok(Self {
            compositor: bind!("wl_compositor", 5, needed),
            shm: bind!("wl_shm", 1, needed),
            shell: bind!("xdg_wm_base", 4, needed),
            seat: bind!("wl_seat", 7, needed),
            clipboard: bind!("wl_data_device_manager", 3, needed),
            primary: bind!("zwp_primary_selection_device_manager_v1", 1),
            frames: bind!("zxdg_decoration_manager_v1", 1),
            panels: bind!("zwlr_layer_shell_v1", 4),
            shapes: bind!("wp_cursor_shape_manager_v1", 1),
            describer: bind!("ristux_describer_v1", 1),
            awake: bind!("zwp_idle_inhibit_manager_v1", 1),
        })
    }
}

/// Writes the rows that have a part of the region. A few pixels too many cost less than a call for
/// each row.
fn copy_rows(picture: &Picture, region: &Region, file: &File) -> io::Result<()> {
    let row = picture.width as usize;
    let mut bands: Vec<(i32, i32)> = region
        .rects()
        .iter()
        .map(|it| (it.y, it.bottom()))
        .collect();
    bands.sort_unstable();
    let mut done = 0;
    for (top, bottom) in bands {
        let top = top.max(done);
        if top >= bottom {
            continue;
        }
        let pixels = &picture.pixels[top as usize * row..bottom as usize * row];
        file.write_all_at(system::bytes(pixels), (top as usize * row * 4) as u64)?;
        done = bottom;
    }
    Ok(())
}

/// A file that a program waits for, together with its window.
pub fn watch(file: BorrowedFd<'_>, wants_to_write: bool) -> Watch<'_> {
    Watch {
        file,
        wants_to_write,
        is_ready: false,
    }
}

type Events = VecDeque<Event>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rows_that_changed_are_written() {
        let picture = Picture {
            pixels: (0..100).collect(),
            ..Picture::new(10, 10)
        };
        let path = std::env::temp_dir().join(format!("ristux-window-{}", std::process::id()));
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(400).unwrap();
        let mut region = Region::default();
        region.add(Rect::new(2, 3, 1, 2));
        region.add(Rect::new(7, 4, 2, 2));
        copy_rows(&picture, &region, &file).unwrap();
        let mut bytes = [0; 400];
        file.read_exact_at(&mut bytes, 0).unwrap();
        let _ = std::fs::remove_file(&path);
        let pixels: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|it| u32::from_ne_bytes(*it))
            .collect();
        assert!(pixels[..30].iter().chain(&pixels[60..]).all(|it| *it == 0));
        assert_eq!(pixels[30..60], picture.pixels[30..60]);
    }
}
