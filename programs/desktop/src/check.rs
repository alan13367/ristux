//! `desktop_check`: a program with windows, that checks how the desktop treats it.
//!
//! `seat -f USER /bin/desktop /bin/desktop_check` runs all checks that need nobody. With `show` it
//! opens two windows, and says what it hears, for a test that moves the mouse and types.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, FromRawFd},
        unix::fs::{FileExt, MetadataExt},
    },
    process::ExitCode,
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer::{self, WlPointer},
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::{
    decoration::zv1::client::{
        zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
    },
    shell::client::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::{Anchor, Gravity, XdgPositioner},
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};
use wayland_protocols_wlr::{
    foreign_toplevel::v1::client::{
        zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
        zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
    },
    layer_shell::v1::client::{
        zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor as Side, ZwlrLayerSurfaceV1},
    },
};

const TITLE_HEIGHT: i32 = 34;

/// What the desktop has said. Windows have numbers.
#[derive(Default)]
struct Heard {
    globals: Vec<(u32, String, u32)>,
    screen: (i32, i32),
    /// The size and the states of each window.
    sizes: [(i32, i32); 4],
    states: [Vec<u32>; 4],
    popup: Option<[i32; 4]>,
    closed: Vec<usize>,
    configured: usize,
    released: usize,
    frames: usize,
    /// The GPU that the desktop has, how many formats there are, and what became of buffers there.
    device: Vec<u8>,
    formats: usize,
    made: Vec<Option<WlBuffer>>,
    text: Vec<String>,
    keymap: Option<Vec<u8>>,
    /// What another program has copied, and its kinds.
    offer: Option<WlDataOffer>,
    kinds: Vec<String>,
    selections: usize,
    cancelled: usize,
    is_keymap_safe: bool,
    /// The sizes of panels, in the order in which they came.
    panels: Vec<(u32, u32)>,
    /// The windows in the list, by their titles, with their states.
    others: Vec<(ZwlrForeignToplevelHandleV1, String, Vec<u32>)>,
    is_talking: bool,
    /// The surfaces by window.
    surfaces: Vec<WlSurface>,
}

impl Heard {
    fn note(&mut self, text: String) {
        if self.is_talking {
            println!("desktop_check hears: {text}");
        }
        self.text.push(text);
    }

    fn number(&self, surface: &WlSurface) -> usize {
        self.surfaces
            .iter()
            .position(|it| it == surface)
            .unwrap_or(9)
    }
}

impl Dispatch<WlRegistry, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            heard.globals.push((name, interface, version));
        }
    }
}

impl Dispatch<WlOutput, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The last one is the one of now.
        if let wl_output::Event::Mode { width, height, .. } = event {
            heard.screen = (width, height);
        }
    }
}

impl Dispatch<XdgWmBase, ()> for Heard {
    fn event(
        _: &mut Self,
        base: &XdgWmBase,
        event: xdg_wm_base::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for Heard {
    fn event(
        heard: &mut Self,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            heard.configured += 1;
        }
    }
}

impl Dispatch<XdgToplevel, usize> for Heard {
    fn event(
        heard: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        window: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let states = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|it| u32::from_ne_bytes(*it));
                heard.states[*window] = states.collect();
                heard.sizes[*window] = (width, height);
            }
            xdg_toplevel::Event::Close => {
                heard.closed.push(*window);
                heard.note(format!("close {window}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgPopup, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } = event
        {
            heard.popup = Some([x, y, width, height]);
        }
    }
}

impl Dispatch<WlBuffer, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            heard.released += 1;
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        match event {
            Event::MainDevice { device } => heard.device = device,
            Event::TrancheFormats { indices } => heard.formats += indices.len() / 2,
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_buffer_params_v1::Event;
        match event {
            Event::Created { buffer } => heard.made.push(Some(buffer)),
            Event::Failed => heard.made.push(None),
            _ => {}
        }
    }

    event_created_child!(Self, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

impl Dispatch<WlCallback, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            heard.frames += 1;
        }
    }
}

impl Dispatch<WlPointer, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let window = heard.number(&surface);
                heard.note(format!(
                    "pointer enters {window} at {surface_x},{surface_y}"
                ));
            }
            wl_pointer::Event::Leave { surface, .. } => {
                let window = heard.number(&surface);
                heard.note(format!("pointer leaves {window}"));
            }
            wl_pointer::Event::Button {
                button,
                state: WEnum::Value(state),
                ..
            } => {
                heard.note(format!("button {button:#x} {state:?}"));
            }
            wl_pointer::Event::AxisDiscrete { discrete, .. } => {
                heard.note(format!("wheel {discrete}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { fd, size, .. } => {
                let mut bytes = vec![0; size as usize];
                let file = File::from(fd);
                heard.keymap = file.read_exact_at(&mut bytes, 0).map(|()| bytes).ok();
                heard.is_keymap_safe = file.set_len(0).is_err();
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                let window = heard.number(&surface);
                heard.note(format!("keyboard enters {window}"));
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let window = heard.number(&surface);
                heard.note(format!("keyboard leaves {window}"));
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(state),
                ..
            } => {
                heard.note(format!("key {key} {state:?}"));
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_locked,
                ..
            } => {
                heard.note(format!("modifiers {mods_depressed} {mods_locked}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlDataDevice, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_device::Event::Selection { id } = event {
            heard.offer = id;
            heard.selections += 1;
        }
    }

    event_created_child!(Heard, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlDataOffer,
        event: wl_data_offer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            heard.kinds.push(mime_type);
        }
    }
}

impl Dispatch<WlDataSource, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &WlDataSource,
        event: wl_data_source::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                let _ = File::from(fd).write_all(format!("{mime_type}: ñandú").as_bytes());
            }
            wl_data_source::Event::Cancelled => heard.cancelled += 1,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        panel: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            panel.ack_configure(serial);
            heard.panels.push((width, height));
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            heard.others.push((toplevel, String::new(), Vec::new()));
        }
    }

    event_created_child!(Heard, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for Heard {
    fn event(
        heard: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let Some(place) = heard.others.iter().position(|other| other.0 == *handle) else {
            return;
        };
        match event {
            Event::Title { title } => heard.others[place].1 = title,
            Event::State { state } => {
                let states = state.as_chunks::<4>().0.iter();
                heard.others[place].2 = states.map(|it| u32::from_ne_bytes(*it)).collect();
            }
            Event::Closed => drop(heard.others.remove(place)),
            _ => {}
        }
    }
}

delegate_noop!(Heard: ignore ZwpLinuxDmabufV1);
delegate_noop!(Heard: ZwlrLayerShellV1);
delegate_noop!(Heard: WlDataDeviceManager);
delegate_noop!(Heard: WlCompositor);
delegate_noop!(Heard: WlSubcompositor);
delegate_noop!(Heard: WlSubsurface);
delegate_noop!(Heard: WlRegion);
delegate_noop!(Heard: WlShmPool);
delegate_noop!(Heard: XdgPositioner);
delegate_noop!(Heard: ZxdgDecorationManagerV1);
delegate_noop!(Heard: ignore WlShm);
delegate_noop!(Heard: ignore WlSurface);
delegate_noop!(Heard: ignore WlSeat);
delegate_noop!(Heard: ignore ZxdgToplevelDecorationV1);

struct Program {
    connection: Connection,
    queue: EventQueue<Heard>,
    heard: Heard,
    compositor: WlCompositor,
    parts: WlSubcompositor,
    shm: WlShm,
    shell: XdgWmBase,
    frames: ZxdgDecorationManagerV1,
    seat: WlSeat,
    clipboard: WlDataDeviceManager,
}

struct Window {
    surface: WlSurface,
    shell: XdgSurface,
    toplevel: XdgToplevel,
}

fn memory(len: usize) -> io::Result<File> {
    // SAFETY: the name ends with a zero, and the number is that of a new file.
    unsafe {
        let fd = libc::memfd_create(c"window".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = File::from_raw_fd(fd);
        file.set_len(len as u64)?;
        Ok(file)
    }
}

impl Program {
    fn new() -> Option<Self> {
        let connection = Connection::connect_to_env().ok()?;
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut heard = Heard::default();
        queue.roundtrip(&mut heard).ok()?;
        let find = |interface: &str| {
            let global = heard
                .globals
                .iter()
                .find(|(_, name, _)| name == interface)?;
            Some((global.0, global.2))
        };
        macro_rules! bind {
            ($name:literal, $most:literal) => {{
                let (name, version) = find($name)?;
                registry.bind(name, version.min($most), &handle, ())
            }};
        }
        let _: WlOutput = bind!("wl_output", 4);
        Some(Self {
            compositor: bind!("wl_compositor", 5),
            parts: bind!("wl_subcompositor", 1),
            shm: bind!("wl_shm", 1),
            shell: bind!("xdg_wm_base", 3),
            frames: bind!("zxdg_decoration_manager_v1", 1),
            seat: bind!("wl_seat", 7),
            clipboard: bind!("wl_data_device_manager", 3),
            connection,
            queue,
            heard,
        })
    }

    /// Everything that was said until now has been answered. Returns whether the connection is
    /// still there.
    fn sync(&mut self) -> bool {
        self.queue.roundtrip(&mut self.heard).is_ok()
    }

    /// Listens until something is so, or for two seconds.
    fn until(&mut self, is_so: impl Fn(&Heard) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            if !self.sync() {
                return false;
            }
            if is_so(&self.heard) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    fn buffer(
        &self,
        size: (i32, i32),
        format: Format,
        color: impl Fn(i32, i32) -> u32,
    ) -> WlBuffer {
        let (width, height) = size;
        let pixels = (0..width * height).flat_map(|at| color(at % width, at / width).to_le_bytes());
        let bytes: Vec<u8> = pixels.collect();
        let file = memory(bytes.len()).expect("no memory for a picture");
        file.write_all_at(&bytes, 0).expect("cannot draw");
        let handle = self.queue.handle();
        let pool = self
            .shm
            .create_pool(file.as_fd(), bytes.len() as i32, &handle, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, format, &handle, ());
        pool.destroy();
        buffer
    }

    fn surface(&mut self) -> WlSurface {
        let surface = self.compositor.create_surface(&self.queue.handle(), ());
        self.heard.surfaces.push(surface.clone());
        surface
    }

    fn window(&mut self, number: usize, title: &str) -> Window {
        let handle = self.queue.handle();
        let surface = self.surface();
        let shell = self.shell.get_xdg_surface(&surface, &handle, ());
        let toplevel = shell.get_toplevel(&handle, number);
        toplevel.set_title(title.into());
        self.frames.get_toplevel_decoration(&toplevel, &handle, ());
        surface.commit();
        Window {
            surface,
            shell,
            toplevel,
        }
    }

    fn show(&self, surface: &WlSurface, buffer: &WlBuffer) {
        surface.attach(Some(buffer), 0, 0);
        surface.damage(0, 0, i32::MAX, i32::MAX);
        surface.commit();
    }
}

struct Checks {
    passed: usize,
    failed: usize,
}

impl Checks {
    fn that(&mut self, name: &str, is_so: bool) {
        if is_so {
            self.passed += 1;
        } else {
            self.failed += 1;
            println!("desktop_check: FAILED: {name}");
        }
    }
}

const PLAIN: Format = Format::Xrgb8888;
const ACTIVE: u32 = xdg_toplevel::State::Activated as u32;
const MAXIMIZED: u32 = xdg_toplevel::State::Maximized as u32;

fn check_windows(checks: &mut Checks, program: &mut Program) {
    let screen = program.heard.screen;
    checks.that("the size of the screen", screen.0 >= 320 && screen.1 >= 200);
    let first = program.window(0, "First");
    checks.that(
        "a window hears its size",
        program.until(|heard| heard.configured > 0),
    );
    checks.that("and may choose it", program.heard.sizes[0] == (0, 0));
    let buffer = program.buffer((300, 200), PLAIN, |_, _| 0x20_80_40);
    first.surface.frame(&program.queue.handle(), ());
    program.show(&first.surface, &buffer);
    checks.that(
        "the buffer comes back",
        program.until(|heard| heard.released == 1),
    );
    checks.that("it was drawn", program.until(|heard| heard.frames == 1));
    checks.that(
        "it is active",
        program.until(|heard| heard.states[0] == [ACTIVE]),
    );

    let second = program.window(1, "Second");
    program.until(|heard| heard.configured > 2);
    let other = program.buffer((200, 100), Format::Argb8888, |_, _| 0x80_40_00_00);
    program.show(&second.surface, &other);
    checks.that(
        "a new one is active",
        program.until(|heard| heard.states[1] == [ACTIVE]),
    );
    checks.that(
        "and the first is not",
        program.until(|heard| heard.states[0].is_empty()),
    );

    second.toplevel.set_maximized();
    let full = (screen.0, screen.1 - TITLE_HEIGHT);
    let is_large = |heard: &Heard| heard.sizes[1] == full && heard.states[1].contains(&MAXIMIZED);
    checks.that("a large window", program.until(is_large));
    second.toplevel.unset_maximized();
    checks.that(
        "a small one again",
        program.until(|heard| heard.sizes[1] == (200, 100)),
    );
    second.toplevel.set_fullscreen(None);
    checks.that(
        "all of the screen",
        program.until(|heard| heard.sizes[1] == screen),
    );
    second.toplevel.unset_fullscreen();
    program.until(|heard| heard.sizes[1] == (200, 100));

    program.seat.get_keyboard(&program.queue.handle(), ());
    checks.that(
        "what the keys type",
        program.until(|heard| {
            let text = heard.keymap.as_deref().unwrap_or_default();
            text.starts_with(b"xkb_keymap {") && text.ends_with(b"};\n\0") && heard.is_keymap_safe
        }),
    );
    checks.that("a new keyboard knows its window", {
        program.until(|heard| heard.text.iter().any(|it| it == "keyboard enters 1"))
    });
    check_popup(checks, program, &second);
    check_parts(checks, program, &first);

    // 60 pictures take a second, and not less.
    let start = Instant::now();
    let count = program.heard.frames;
    let mut is_drawn = true;
    for round in 1..=30 {
        first.surface.frame(&program.queue.handle(), ());
        first.surface.attach(Some(&buffer), 0, 0);
        first.surface.damage(round, 0, 1, 1);
        first.surface.commit();
        while is_drawn && program.heard.frames < count + round as usize {
            is_drawn = program.queue.blocking_dispatch(&mut program.heard).is_ok();
        }
    }
    let millis = start.elapsed().as_millis();
    checks.that(
        &format!("30 pictures in {millis} ms"),
        is_drawn && (450..1500).contains(&millis),
    );

    second.toplevel.destroy();
    second.shell.destroy();
    second.surface.destroy();
    checks.that(
        "the first is active again",
        program.until(|heard| heard.states[0] == [ACTIVE]),
    );
    first.surface.attach(None, 0, 0);
    first.surface.commit();
    checks.that("a window can hide", program.sync());
}

fn check_popup(checks: &mut Checks, program: &mut Program, window: &Window) {
    let handle = program.queue.handle();
    let surface = program.surface();
    let shell = program.shell.get_xdg_surface(&surface, &handle, ());
    let place = program.shell.create_positioner(&handle, ());
    place.set_size(80, 50);
    place.set_anchor_rect(10, 10, 20, 20);
    place.set_anchor(Anchor::BottomLeft);
    place.set_gravity(Gravity::BottomRight);
    let popup = shell.get_popup(Some(&window.shell), &place, &handle, ());
    surface.commit();
    checks.that("a menu below its button", {
        program.until(|heard| heard.popup.is_some());
        program.heard.popup == Some([10, 30, 80, 50])
    });
    let buffer = program.buffer((80, 50), PLAIN, |_, _| 0xff_ff_ff);
    let before = program.heard.frames;
    surface.frame(&handle, ());
    program.show(&surface, &buffer);
    checks.that("it is drawn", program.until(|heard| heard.frames > before));
    popup.destroy();
    shell.destroy();
    surface.destroy();
    checks.that("it closes", program.sync());
}

fn check_parts(checks: &mut Checks, program: &mut Program, window: &Window) {
    let handle = program.queue.handle();
    let surface = program.surface();
    let part = program
        .parts
        .get_subsurface(&surface, &window.surface, &handle, ());
    part.set_position(20, 20);
    let buffer = program.buffer((30, 30), PLAIN, |_, _| 0xff_00_00);
    let before = program.heard.frames;
    surface.frame(&handle, ());
    program.show(&surface, &buffer);
    program.sync();
    std::thread::sleep(Duration::from_millis(100));
    program.sync();
    checks.that(
        "a part waits for its window",
        program.heard.frames == before,
    );
    window.surface.commit();
    checks.that(
        "and comes with it",
        program.until(|heard| heard.frames > before),
    );
    part.destroy();
    surface.destroy();
    checks.that("it goes", program.sync());
}

/// One program copies, and another one pastes.
fn check_clipboard(checks: &mut Checks) {
    let (Some(mut writer), Some(mut reader)) = (Program::new(), Program::new()) else {
        checks.that("two programs", false);
        return;
    };
    let show = |program: &mut Program| {
        let window = program.window(0, "Clipboard");
        program.until(|heard| heard.configured > 0);
        let buffer = program.buffer((100, 100), PLAIN, |_, _| 0);
        program.show(&window.surface, &buffer);
        program.until(|heard| heard.states[0] == [ACTIVE]);
        window
    };
    let copy = |program: &Program, device: &WlDataDevice| {
        let source = program
            .clipboard
            .create_data_source(&program.queue.handle(), ());
        source.offer("text/plain".into());
        source.offer("text/html".into());
        device.set_selection(Some(&source), 0);
    };
    let device = |program: &Program| {
        program
            .clipboard
            .get_data_device(&program.seat, &program.queue.handle(), ())
    };
    let first = show(&mut writer);
    let from = device(&writer);
    copy(&writer, &from);
    let to = device(&reader);
    checks.that("copying", writer.until(|heard| heard.selections == 2));
    reader.sync();
    checks.that(
        "a program in the background knows nothing",
        reader.heard.selections == 0,
    );
    copy(&reader, &to);
    checks.that(
        "and cannot copy",
        reader.until(|heard| heard.cancelled == 1),
    );

    let _second = show(&mut reader);
    let has_offer = reader.until(|heard| heard.offer.is_some());
    checks.that(
        "the kinds",
        has_offer && reader.heard.kinds == ["text/plain", "text/html"],
    );
    let mut text = String::new();
    if let (Some(offer), Ok((mut ours, theirs))) = (&reader.heard.offer, io::pipe()) {
        offer.receive("text/plain".into(), theirs.as_fd());
        reader.sync();
        drop(theirs);
        writer.sync();
        writer.sync();
        let _ = ours.read_to_string(&mut text);
    }
    checks.that("pasting", text == "text/plain: ñandú");
    copy(&reader, &to);
    checks.that("what was there is gone", {
        reader.sync();
        writer.until(|heard| heard.cancelled == 1)
    });
    let handle = writer.queue.handle();
    let things = writer.clipboard.create_data_source(&handle, ());
    let before = writer.heard.cancelled;
    from.start_drag(Some(&things), &first.surface, None, 0);
    checks.that("pulling needs a button", {
        writer.until(|heard| heard.cancelled == before + 1)
    });
    // Its text goes with it.
    drop(reader);
    checks.that(
        "nothing is left",
        writer.until(|heard| heard.offer.is_none()),
    );
}

/// What a program does wrong is only bad for itself.
/// Pictures in the memory of the GPU. Without one, the desktop must not offer that.
/// Many programs ask for the time of the next picture right before they send one. That must not cost
/// them a picture.
fn check_rhythm(checks: &mut Checks) {
    const ROUNDS: u32 = 30;
    let Some(mut program) = Program::new() else {
        checks.that("another connection", false);
        return;
    };
    let window = program.window(0, "Rhythm");
    program.sync();
    let handle = program.queue.handle();
    let buffers =
        [0x20_40_60, 0x60_40_20].map(|color| program.buffer((64, 64), PLAIN, |_, _| color));
    let mut time = |asks_first: bool| {
        let start = Instant::now();
        for round in 0..ROUNDS {
            let before = program.heard.frames;
            window.surface.frame(&handle, ());
            if asks_first {
                window.surface.commit();
                program.sync();
                std::thread::sleep(Duration::from_micros(500));
            }
            program.show(&window.surface, &buffers[round as usize % 2]);
            while program.heard.frames == before {
                if program.queue.blocking_dispatch(&mut program.heard).is_err() {
                    return None;
                }
            }
        }
        Some(start.elapsed())
    };
    let (usual, asked) = (time(false), time(true));
    checks.that(
        &format!("the time of a picture is no picture of its own ({usual:?}, {asked:?})"),
        usual
            .zip(asked)
            .is_some_and(|(usual, asked)| asked < usual * 3 / 2),
    );
}

fn check_graphics(checks: &mut Checks) {
    const NAME: &str = "zwp_linux_dmabuf_v1";
    const XRGB: u32 = u32::from_le_bytes(*b"XR24");
    const SIZE: i32 = 256;
    let connect = || {
        let program = Program::new()?;
        let mut globals = program.heard.globals.iter();
        let (name, _, version) = globals.find(|(_, name, _)| name == NAME)?;
        let handle = program.queue.handle();
        let registry = program.connection.display().get_registry(&handle, ());
        let offer: ZwpLinuxDmabufV1 = registry.bind(*name, *version, &handle, ());
        Some((program, offer))
    };
    let device = ristux_gpu::Device::open().ok();
    let connected = connect();
    let is_off = std::env::var("RISTUX_PAINTER").is_ok_and(|name| name == "cpu");
    checks.that(
        "pictures on the GPU are possible if there is one",
        connected.is_some() == (device.is_some() && !is_off),
    );
    let (Some(device), Some((mut program, offer))) = (device, connected) else {
        return;
    };
    let handle = program.queue.handle();
    offer.get_default_feedback(&handle, ());
    program.sync();
    let number = std::fs::metadata("/dev/dri/renderD128").map_or(0, |it| it.rdev());
    checks.that(
        "which GPU it is",
        program.heard.device == number.to_ne_bytes(),
    );
    checks.that("formats", program.heard.formats == 6);

    let len = (SIZE * SIZE * 4) as usize;
    let mut memory = device.buffer(len).expect("no memory on the GPU");
    memory.words_mut().fill(0xff_80_20);
    let file = memory.file().expect("no file of a buffer");
    let row = SIZE as u32 * 4;
    let describe =
        |program: &Program, offer: &ZwpLinuxDmabufV1, [plane, start, row]: [u32; 3], order: u64| {
            let params = offer.create_params(&program.queue.handle(), ());
            let (high, low) = ((order >> 32) as u32, order as u32);
            params.add(file.as_fd(), plane, start, row, high, low);
            params
        };
    let good = [0, 0, row];
    let none = Flags::empty();
    let window = program.window(0, "Graphics");
    program.sync();
    let buffers = [0, 1].map(|_| {
        let params = describe(&program, &offer, good, 0);
        params.create_immed(SIZE, SIZE, XRGB, none, &handle, ())
    });
    let released = program.heard.released;
    program.show(&window.surface, &buffers[0]);
    window.surface.frame(&handle, ());
    window.surface.commit();
    let frames = program.heard.frames;
    checks.that("it is shown", program.until(|heard| heard.frames > frames));
    checks.that("and kept", program.heard.released == released);
    program.show(&window.surface, &buffers[0]);
    program.sync();
    checks.that(
        "also when it comes again",
        program.heard.released == released,
    );
    program.show(&window.surface, &buffers[1]);
    checks.that(
        "the next one sets it free",
        program.until(|heard| heard.released == released + 1),
    );
    let usual = program.buffer((SIZE, SIZE), PLAIN, |_, _| 0x20_80_ff);
    program.show(&window.surface, &usual);
    checks.that(
        "a usual one, too",
        program.until(|heard| heard.released == released + 3),
    );
    program.show(&window.surface, &buffers[0]);
    window.surface.attach(None, 0, 0);
    window.surface.commit();
    checks.that(
        "and nothing",
        program.until(|heard| heard.released == released + 4),
    );

    // The GPU changes the picture until a number is there, so it is finished when this program wants.
    let mut work = device.buffer(1 << 16).expect("no memory on the GPU");
    let mut number = device.buffer(4096).expect("no memory on the GPU");
    let place = [number.address as u32, (number.address >> 32) as u32];
    let first = work.address;
    let mut start = |program: &mut Program, round: u32| {
        const WAIT_FOR_NUMBER: u32 = 0x1c << 23 | 1 << 15 | 4 << 12 | 3;
        const END: u32 = 0x0500_0000;
        let at = 16 * round as usize;
        let commands = [WAIT_FOR_NUMBER, round, place[0], place[1], 0, END];
        work.words_mut()[at..][..commands.len()].copy_from_slice(&commands);
        let is_started = device.change(&file, first + at as u64 * 4).is_ok();
        program.show(&window.surface, &buffers[round as usize % 2]);
        is_started
    };
    let mut end = |round: u32| number.words_mut()[0] = round;
    program.show(&window.surface, &buffers[0]);
    program.sync();
    let released = program.heard.released;
    let is_started = start(&mut program, 1);
    std::thread::sleep(Duration::from_millis(50));
    program.sync();
    let is_kept = program.heard.released == released;
    checks.that("an unfinished picture waits", is_started && is_kept);
    end(1);
    checks.that(
        "until the GPU has finished it",
        program.until(|heard| heard.released == released + 1),
    );
    // It can also be finished just before the desktop starts to wait for it.
    let is_never_forgotten = (2..300).all(|round| {
        let is_started = start(&mut program, round);
        let _ = program.connection.flush();
        let moment = Instant::now() + Duration::from_micros(u64::from(round % 100) * 3);
        while Instant::now() < moment {
            std::hint::spin_loop();
        }
        end(round);
        is_started && program.until(|heard| heard.released == released + round as usize)
    });
    checks.that("whenever that is", is_never_forgotten);

    describe(&program, &offer, good, 0).create(SIZE, SIZE, XRGB, none);
    describe(&program, &offer, good, 0).create(SIZE, SIZE, XRGB, Flags::YInvert);
    let params = offer.create_params(&handle, ());
    let null = File::open("/dev/null").expect("no /dev/null");
    params.add(null.as_fd(), 0, 0, row, 0, 0);
    params.create(SIZE, SIZE, XRGB, none);
    program.until(|heard| heard.made.len() == 3);
    let made: Vec<bool> = program.heard.made.iter().map(Option::is_some).collect();
    checks.that("a buffer can be asked for", made == [true, false, false]);

    for (name, plane, order, format, height) in [
        ("rows that are too short", [0, 0, row - 4], 0, XRGB, SIZE),
        ("a picture that is too high", good, 0, XRGB, SIZE + 1),
        ("one without a height", good, 0, XRGB, 0),
        ("a start behind the end", [0, 1 << 30, row], 0, XRGB, SIZE),
        ("an unknown format", good, 0, 7, SIZE),
        ("an unknown order", good, 7, XRGB, SIZE),
        ("a fifth plane", [4, 0, row], 0, XRGB, SIZE),
        ("only the second plane", [1, 0, row], 0, XRGB, SIZE),
    ] {
        let Some((mut program, offer)) = connect() else {
            checks.that("another connection", false);
            return;
        };
        let params = describe(&program, &offer, plane, order);
        params.create_immed(SIZE, height, format, none, &program.queue.handle(), ());
        checks.that(name, !(program.sync() && program.sync()));
        let has_reason = program.connection.protocol_error().is_some();
        checks.that(&format!("{name}: the reason"), has_reason);
    }
    checks.that("others go on", program.sync());
}

fn check_errors(checks: &mut Checks) {
    let mut wrong = |name: &str, is_error: bool, act: &dyn Fn(&mut Program)| {
        let Some(mut program) = Program::new() else {
            checks.that("another connection", false);
            return;
        };
        act(&mut program);
        let is_there = program.sync() && program.sync();
        checks.that(name, is_there != is_error);
        let has_reason = program.connection.protocol_error().is_some();
        checks.that(&format!("{name}: the reason"), has_reason == is_error);
    };
    let pool = |program: &Program, len: usize, claimed: i32, buffer: [i32; 4]| {
        let file = memory(len).expect("no memory");
        let handle = program.queue.handle();
        let pool = program.shm.create_pool(file.as_fd(), claimed, &handle, ());
        let [offset, width, height, row] = buffer;
        pool.create_buffer(offset, width, height, row, PLAIN, &handle, ())
    };
    for (name, buffer) in [
        ("a buffer behind the end", [4, 32, 32, 128]),
        ("a negative start", [-4, 8, 8, 32]),
        ("rows that overlap", [0, 32, 2, 16]),
        ("a huge buffer", [0, i32::MAX, i32::MAX, i32::MAX]),
        ("a buffer of nothing", [0, 0, 0, 0]),
    ] {
        wrong(name, true, &|program| {
            pool(program, 4096, 4096, buffer);
        });
    }
    wrong("a file that is no memory", true, &|program| {
        let (end, _other) = std::os::unix::net::UnixStream::pair().expect("no sockets");
        program
            .shm
            .create_pool(end.as_fd(), 4096, &program.queue.handle(), ());
    });
    // The memory ends before the picture does.
    wrong("a file that is too short", false, &|program| {
        let window = program.window(0, "Short");
        program.sync();
        let buffer = pool(program, 100, 1 << 20, [0, 512, 512, 2048]);
        program.show(&window.surface, &buffer);
    });
    wrong("a picture before the size", true, &|program| {
        let handle = program.queue.handle();
        let surface = program.surface();
        let shell = program.shell.get_xdg_surface(&surface, &handle, ());
        shell.get_toplevel(&handle, 0);
        let buffer = program.buffer((10, 10), PLAIN, |_, _| 0);
        program.show(&surface, &buffer);
    });
    wrong("a part of itself", true, &|program| {
        let surface = program.surface();
        let handle = program.queue.handle();
        program
            .parts
            .get_subsurface(&surface, &surface, &handle, ());
    });
    wrong("two roles", true, &|program| {
        let window = program.window(0, "Both");
        let parent = program.surface();
        let handle = program.queue.handle();
        program
            .parts
            .get_subsurface(&window.surface, &parent, &handle, ());
    });
    wrong("a chain of parts without an end", true, &|program| {
        let handle = program.queue.handle();
        let mut parent = program.surface();
        for _ in 0..100 {
            let surface = program.surface();
            program.parts.get_subsurface(&surface, &parent, &handle, ());
            parent = surface;
        }
    });
    wrong("a menu without a place", true, &|program| {
        let window = program.window(0, "Menu");
        let handle = program.queue.handle();
        let surface = program.surface();
        let shell = program.shell.get_xdg_surface(&surface, &handle, ());
        let place = program.shell.create_positioner(&handle, ());
        shell.get_popup(Some(&window.shell), &place, &handle, ());
    });
    // More than fits into the socket, and nothing is read.
    wrong("a program that does not listen", false, &|program| {
        for _ in 0..200 {
            program.window(0, "Many");
        }
        let _ = program.connection.flush();
        std::thread::sleep(Duration::from_millis(200));
    });
}

/// How much memory the compositor uses, in KiB.
fn memory_of_desktop() -> usize {
    let parent = std::os::unix::process::parent_id();
    let status = std::fs::read_to_string(format!("/proc/{parent}/status")).unwrap_or_default();
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
    let number = line.and_then(|line| line.split_whitespace().next()?.parse().ok());
    number.unwrap_or(usize::MAX)
}

/// The processor time that the compositor has used, in hundredths of a second.
fn time_of_desktop() -> u64 {
    let parent = std::os::unix::process::parent_id();
    let line = std::fs::read_to_string(format!("/proc/{parent}/stat")).unwrap_or_default();
    // The name of the program is in brackets, and the third value comes after it.
    let rest = line.rsplit_once(')').map_or("", |(_, rest)| rest);
    let numbers = rest.split_whitespace().skip(11).take(2);
    numbers
        .filter_map(|number| number.parse::<u64>().ok())
        .sum()
}

/// Two windows for a test that looks at the screen, moves the mouse, and types.
fn show(program: &mut Program) {
    let handle = program.queue.handle();
    program.heard.is_talking = true;
    let first = program.window(0, "First");
    program.sync();
    let buffer = program.buffer((400, 300), PLAIN, |x, y| {
        if (x / 20 + y / 20) % 2 == 0 {
            0xf0_f0_f0
        } else {
            0xd0_d8_e8
        }
    });
    program.show(&first.surface, &buffer);
    program.sync();
    let second = program.window(1, "Second");
    program.sync();
    // Half of what is below can be seen.
    let buffer = program.buffer((300, 200), Format::Argb8888, |_, _| 0x80_60_00_00);
    program.show(&second.surface, &buffer);
    program.sync();
    program.seat.get_pointer(&handle, ());
    program.seat.get_keyboard(&handle, ());
    program.sync();
    println!("desktop_check: two windows");
    let _ = io::stdout().flush();
    while program.heard.closed.len() < 2 {
        if program.queue.blocking_dispatch(&mut program.heard).is_err() {
            return;
        }
        // The size that the user wants.
        for (number, window) in [(0, &first), (1, &second)] {
            if program.heard.closed.contains(&number) {
                window.surface.attach(None, 0, 0);
                window.surface.commit();
                continue;
            }
            let size = std::mem::take(&mut program.heard.sizes[number]);
            if size.0 > 0 && size.1 > 0 {
                let color = [0xff_40_80_40, 0x80_00_00_60][number];
                let buffer = program.buffer(size, Format::Argb8888, |_, _| color);
                program.show(&window.surface, &buffer);
                program
                    .heard
                    .note(format!("size {number} {}x{}", size.0, size.1));
            }
        }
    }
}

/// How many pictures a second a program can show, and what each costs the desktop.
fn measure(program: &mut Program) {
    const TIME: Duration = Duration::from_millis(2500);
    let handle = program.queue.handle();
    let (width, height) = program.heard.screen;
    let window = program.window(0, "Speed");
    program.sync();
    let pictures = |program: &Program, format, colors: [u32; 2]| {
        colors.map(|color| {
            program.buffer((width, height), format, |x, y| {
                color ^ u32::from((x / 40 + y / 40) % 2 == 0) * 0x10_10_10
            })
        })
    };
    let opaque = pictures(program, PLAIN, [0x20_40_60, 0x60_40_20]);
    let clear = pictures(program, Format::Argb8888, [0x80_20_30_10, 0x80_10_30_20]);
    println!(
        "desktop_check: {width}x{height}: pictures in a second, and ms of the desktop for each"
    );
    for (name, buffers, part) in [
        ("a picture that changes", &opaque, (width, height)),
        ("one that is clear", &clear, (width, height)),
        ("a line of it", &opaque, (900, 30)),
    ] {
        program.show(&window.surface, &buffers[0]);
        program.sync();
        std::thread::sleep(Duration::from_millis(300));
        let (first, before, start) = (program.heard.frames, time_of_desktop(), Instant::now());
        let mut count = 0;
        while start.elapsed() < TIME {
            window.surface.frame(&handle, ());
            window.surface.attach(Some(&buffers[count % 2]), 0, 0);
            window.surface.damage(0, 0, part.0, part.1);
            window.surface.commit();
            count += 1;
            while program.heard.frames < first + count {
                if program.queue.blocking_dispatch(&mut program.heard).is_err() {
                    return;
                }
            }
        }
        let rate = count as f64 / start.elapsed().as_secs_f64();
        let used = (time_of_desktop() - before) as f64 * 10.0 / count as f64;
        println!("desktop_check: {name:24} {rate:6.1} {used:6.2}");
    }
}

/// Panels, and what they know of windows. Only this program may have them, because the desktop has
/// started it.
fn check_panels(checks: &mut Checks, program: &mut Program) {
    use zwlr_foreign_toplevel_handle_v1::State;
    let handle = program.queue.handle();
    let registry = program.connection.display().get_registry(&handle, ());
    let find = |heard: &Heard, wanted: &str| {
        let global = heard.globals.iter().find(|(_, name, _)| name == wanted);
        global.map(|(name, ..)| *name)
    };
    let names = ["zwlr_layer_shell_v1", "zwlr_foreign_toplevel_manager_v1"];
    let [Some(panels), Some(windows)] = names.map(|name| find(&program.heard, name)) else {
        checks.that("a program of the desktop may have panels", false);
        return;
    };
    let other = Program::new();
    let is_hidden =
        other.is_some_and(|it| names.iter().all(|name| find(&it.heard, name).is_none()));
    checks.that("others do not know that there are panels", is_hidden);
    let panels: ZwlrLayerShellV1 = registry.bind(panels, 4, &handle, ());
    let screen = program.heard.screen;

    let window = program.window(2, "Beside a panel");
    let buffer = program.buffer((300, 200), Format::Xrgb8888, |_, _| 0x40_40_40);
    program.sync();
    program.show(&window.surface, &buffer);
    window.toplevel.set_maximized();
    let whole = (screen.0, screen.1 - 34);
    let is_whole = program.until(|heard| heard.sizes[2] == whole);
    checks.that("a window can have all of the screen", is_whole);

    let surface = program.surface();
    let layer = zwlr_layer_shell_v1::Layer::Top;
    let panel = panels.get_layer_surface(&surface, None, layer, "check".into(), &handle, ());
    panel.set_size(0, 50);
    panel.set_anchor(Side::Bottom | Side::Left | Side::Right);
    panel.set_exclusive_zone(50);
    surface.commit();
    let is_wide = program.until(|heard| heard.panels == [(screen.0 as u32, 50)]);
    checks.that("a panel is as wide as the screen", is_wide);
    let smaller = (whole.0, whole.1 - 50);
    let is_smaller = program.until(|heard| heard.sizes[2] == smaller);
    checks.that("a large window leaves room for it", is_smaller);
    let buffer = program.buffer((screen.0, 50), Format::Argb8888, |_, _| 0x80_00_00_00);
    program.show(&surface, &buffer);
    panel.set_layer(zwlr_layer_shell_v1::Layer::Bottom);
    panel.set_exclusive_zone(20);
    surface.commit();
    let is_larger = program.until(|heard| heard.sizes[2] == (whole.0, whole.1 - 20));
    checks.that("a panel can take less room later", is_larger);

    let manager: ZwlrForeignToplevelManagerV1 = registry.bind(windows, 3, &handle, ());
    let title = "Beside a panel";
    let has = |heard: &Heard, state: State, is_so: bool| {
        let other = heard.others.iter().find(|other| other.1 == title);
        other.is_some_and(|other| other.2.contains(&(state as u32)) == is_so)
    };
    let is_known = program.until(|heard| has(heard, State::Maximized, true));
    checks.that("the list has the window and its state", is_known);
    let others = program.heard.others.iter();
    let known = others
        .clone()
        .find(|other| other.1 == title)
        .map(|other| other.0.clone());
    if let Some(known) = known {
        known.set_minimized();
        let is_so = program.until(|heard| has(heard, State::Minimized, true));
        checks.that("a panel can hide a window", is_so);
        known.activate(&program.seat);
        let is_so = program.until(|heard| {
            has(heard, State::Minimized, false) && has(heard, State::Activated, true)
        });
        checks.that("a panel can show it again", is_so);
        window.toplevel.set_title("Another".into());
        let is_so = program.until(|heard| heard.others.iter().any(|it| it.1 == "Another"));
        checks.that("a panel hears of new titles", is_so);
        known.close();
        let is_so = program.until(|heard| heard.closed.contains(&2));
        checks.that("a panel can ask a window to close", is_so);
    }
    let count = program.heard.others.len();
    window.toplevel.destroy();
    window.shell.destroy();
    window.surface.destroy();
    let is_gone = program.until(|heard| heard.others.len() == count - 1);
    checks.that("a window that is gone leaves the list", is_gone);
    manager.stop();
    panel.destroy();
    surface.destroy();
    program.heard.closed.clear();
    checks.that("a panel can go", program.sync());
}

fn main() -> ExitCode {
    let Some(mut program) = Program::new() else {
        println!("desktop_check: there is no desktop");
        return ExitCode::FAILURE;
    };
    program.sync();
    if std::env::args().nth(1).as_deref() == Some("show") {
        show(&mut program);
        return ExitCode::SUCCESS;
    }
    if std::env::args().nth(1).as_deref() == Some("speed") {
        measure(&mut program);
        return ExitCode::SUCCESS;
    }
    let mut checks = Checks {
        passed: 0,
        failed: 0,
    };
    check_windows(&mut checks, &mut program);
    check_panels(&mut checks, &mut program);
    check_clipboard(&mut checks);
    check_errors(&mut checks);
    check_rhythm(&mut checks);
    check_graphics(&mut checks);
    checks.that("the desktop is still there", program.sync());
    let before = time_of_desktop();
    std::thread::sleep(Duration::from_secs(1));
    let used = time_of_desktop() - before;
    checks.that(
        &format!("it rests while nothing changes ({used} ticks)"),
        used <= 1,
    );
    let memory = memory_of_desktop();
    println!("desktop_check: the desktop has used {before} ticks and {memory} KiB");
    checks.that(&format!("it uses {memory} KiB of memory"), memory < 40_000);
    let Checks { passed, failed } = checks;
    println!("desktop_check: {passed} passed, {failed} failed");
    ExitCode::from(u8::from(failed > 0))
}
