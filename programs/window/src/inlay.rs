//! A part of a window with pictures of the GPU, such as a film.
//!
//! It has a queue of its own, so that another thread can show pictures there, however busy that of
//! the window is.

use std::{
    error::Error,
    io,
    os::fd::{AsFd, BorrowedFd},
    time::Duration,
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use crate::{Watch, Window, dispatch, flush, read, system};

/// `XR24`: blue, green, red, and a byte without meaning
const FORMAT: u32 = u32::from_le_bytes(*b"XR24");

#[derive(Default)]
struct State {
    globals: Vec<(u32, String)>,
    waits_for_frame: bool,
    /// What the desktop still reads
    busy: Vec<WlBuffer>,
}

/// A picture in memory of the GPU that the desktop knows
pub struct Shown(WlBuffer);

impl Drop for Shown {
    fn drop(&mut self) {
        self.0.destroy();
    }
}

/// It covers the window from its upper left corner on. Clicks go to the window.
pub struct Inlay {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    surface: WlSurface,
    place: WlSubsurface,
    pictures: ZwpLinuxDmabufV1,
}

impl Inlay {
    /// Fails if the desktop does not take pictures from the GPU.
    pub(crate) fn new(connection: &Connection, window: &WlSurface) -> Result<Self, Box<dyn Error>> {
        let mut queue = connection.new_event_queue();
        let handle = queue.handle();
        let registry = connection.display().get_registry(&handle, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        let find = |name: &str| {
            let global = state.globals.iter().find(|(_, it)| it == name);
            global
                .map(|(number, _)| *number)
                .ok_or(format!("the desktop has no {name}"))
        };
        let compositor = find(WlCompositor::interface().name)?;
        let compositor: WlCompositor = registry.bind(compositor, 4, &handle, ());
        let places = find(WlSubcompositor::interface().name)?;
        let places: WlSubcompositor = registry.bind(places, 1, &handle, ());
        let pictures = find(ZwpLinuxDmabufV1::interface().name)?;
        let pictures = registry.bind(pictures, 3, &handle, ());
        let surface = compositor.create_surface(&handle, ());
        let place = places.get_subsurface(&surface, window, &handle, ());
        place.set_desync();
        let nowhere = compositor.create_region(&handle, ());
        surface.set_input_region(Some(&nowhere));
        nowhere.destroy();
        connection.flush()?;
        Ok(Self {
            connection: connection.clone(),
            queue,
            state,
            surface,
            place,
            pictures,
        })
    }

    /// Tells the desktop of a picture without tiles in memory of the GPU.
    pub fn add(&self, file: BorrowedFd, (width, height): (i32, i32), row: u32) -> Shown {
        let handle = self.queue.handle();
        let parameters = self.pictures.create_params(&handle, ());
        parameters.add(file, 0, 0, row, 0, 0);
        let buffer = parameters.create_immed(width, height, FORMAT, Flags::empty(), &handle, ());
        parameters.destroy();
        Shown(buffer)
    }

    /// Whether the desktop no longer reads it
    pub fn is_free(&self, picture: &Shown) -> bool {
        !self.state.busy.contains(&picture.0)
    }

    /// The desktop has taken what was shown last.
    pub fn can_show(&self) -> bool {
        !self.state.waits_for_frame
    }

    pub fn show(&mut self, picture: &Shown) {
        self.surface.attach(Some(&picture.0), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.frame(&self.queue.handle(), ());
        self.surface.commit();
        self.state.waits_for_frame = true;
        self.state.busy.push(picture.0.clone());
    }

    /// Takes it from the window until there is another picture.
    pub fn hide(&mut self) {
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.state.waits_for_frame = false;
    }

    /// Waits until the desktop says something, one of the files is ready, or some time is over.
    pub fn wait(&mut self, files: &mut [Watch], timeout: Option<Duration>) -> io::Result<()> {
        dispatch(&mut self.queue, &mut self.state)?;
        flush(&self.connection)?;
        let guard = self.queue.prepare_read();
        let timeout = match guard {
            Some(_) => timeout,
            None => Some(Duration::ZERO),
        };
        let connection = self.connection.as_fd();
        if let Some(is_ready) = system::wait(connection, files, &[], timeout)?
            && let Some(guard) = guard.filter(|_| is_ready.connection)
        {
            read(guard)?;
        }
        dispatch(&mut self.queue, &mut self.state)
    }
}

impl Drop for Inlay {
    fn drop(&mut self) {
        self.place.destroy();
        self.surface.destroy();
        let _ = self.connection.flush();
    }
}

impl Window {
    /// A part of this window for pictures of the GPU, which another thread can have.
    pub fn inlay(&self) -> Result<Inlay, Box<dyn Error>> {
        Inlay::new(&self.connection, &self.surface)
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            state.globals.push((name, interface));
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.waits_for_frame = false;
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        _: wl_buffer::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.busy.retain(|busy| busy != buffer);
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwpLinuxBufferParamsV1);
