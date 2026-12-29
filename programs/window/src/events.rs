//! What the desktop says.

use std::{
    fs::File,
    os::unix::fs::FileExt,
    time::{Duration, Instant},
};

use ristux_keyboard::{Keyboard, Layout, Typed, scancodes};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, KeyState, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer::{self, Axis, ButtonState, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::{
    cursor_shape::v1::client::{
        wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
        wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
    },
    idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1,
        zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
    },
};
use wayland_protocols::xdg::{
    decoration::zv1::client::{
        zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
    },
    shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};

use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::ZwlrLayerShellV1,
    zwlr_layer_surface_v1::{Event as Placed, ZwlrLayerSurfaceV1},
};

use crate::{
    Event, Events, Held, Key, Pointer,
    clipboard::Clipboard,
    describer::{RistuxDescriberV1, ristux_describer_v1},
    others::{Other, Workspace},
};
use wayland_protocols::ext::workspace::v1::client::ext_workspace_manager_v1::ExtWorkspaceManagerV1;

/// A second click counts as one until then, if it is close enough.
const SECOND_CLICK_MILLIS: u32 = 400;
const CLOSE: f64 = 4.0;
/// How far a touchpad goes for one step of a wheel.
const STEP: f64 = 15.0;
/// Larger descriptions of keyboards do not exist.
const MOST_KEYMAP: u32 = 1 << 20;

struct Repeat {
    key: Key,
    next: Instant,
}

#[derive(Clone, Copy)]
struct Click {
    button: u32,
    time: u32,
    place: (f64, f64),
    count: u32,
}

pub struct State {
    pub globals: Vec<(u32, String, u32)>,
    pub events: Events,
    pub clipboard: Clipboard,
    /// The number of the last thing that the user did.
    pub serial: u32,
    pub has_focus: bool,
    pub is_fullscreen: bool,
    /// The size to take, with its number.
    pub configured: Option<(u32, (i32, i32))>,
    size: (i32, i32),
    /// Before it was as large as the screen.
    own_size: (i32, i32),
    pub waits_for_frame: bool,
    /// The desktop still reads them.
    pub busy: Vec<WlBuffer>,

    keyboard: Keyboard,
    /// The keys like Shift that count now, and those like Caps Lock.
    modifiers: (u32, u32),
    layout: Layout,
    held: Held,
    repeat: Option<Repeat>,
    delay: Duration,
    /// Between two repetitions, unless there are none.
    period: Option<Duration>,

    /// What the pointer should look like, and the number of its arrival.
    shape: Shape,
    hides_pointer: bool,
    pub pointer: Option<WlPointer>,
    entered: Option<u32>,
    pub shapes: Option<WpCursorShapeDeviceV1>,
    pub describer: Option<RistuxDescriberV1>,

    place: (f64, f64),
    wheel_steps: i32,
    wheel_way: f64,
    last_click: Option<Click>,

    pub others: Vec<Other>,
    pub workspaces: Vec<Workspace>,
    pub workspace_manager: Option<ExtWorkspaceManagerV1>,
    /// The size of the screen in pixels.
    pub screen: (i32, i32),
    /// All that it can have, with how many pictures in a second, and the one of now first.
    pub screen_sizes: Vec<(i32, i32, i32)>,
    /// Those that were told since the last end of a list.
    next_sizes: Vec<(i32, i32, i32)>,
}

impl State {
    pub fn new(size: (i32, i32)) -> Self {
        Self {
            globals: Vec::new(),
            events: Events::new(),
            clipboard: Clipboard::default(),
            serial: 0,
            has_focus: false,
            is_fullscreen: false,
            configured: None,
            size,
            own_size: size,
            waits_for_frame: false,
            busy: Vec::new(),
            keyboard: Keyboard::new(),
            modifiers: (0, 0),
            layout: Layout::US,
            held: Held::default(),
            repeat: None,
            delay: Duration::from_millis(400),
            period: None,
            shape: Shape::Default,
            hides_pointer: false,
            pointer: None,
            entered: None,
            shapes: None,
            describer: None,
            place: (0.0, 0.0),
            wheel_steps: 0,
            wheel_way: 0.0,
            last_click: None,
            others: Vec::new(),
            workspaces: Vec::new(),
            workspace_manager: None,
            screen: (0, 0),
            screen_sizes: Vec::new(),
            next_sizes: Vec::new(),
        }
    }

    pub fn set_shape(&mut self, shape: Shape) {
        if self.shape != shape {
            self.shape = shape;
            self.tell_shape();
        }
    }

    pub fn hide_pointer(&mut self, is_hidden: bool) {
        if self.hides_pointer != is_hidden {
            self.hides_pointer = is_hidden;
            self.tell_shape();
        }
    }

    fn tell_shape(&self) {
        let Some(serial) = self.entered else {
            return;
        };
        match (&self.pointer, &self.shapes) {
            (Some(pointer), _) if self.hides_pointer => pointer.set_cursor(serial, None, 0, 0),
            (_, Some(device)) => device.set_shape(serial, self.shape),
            _ => {}
        }
    }

    pub fn next_repeat(&self) -> Option<Instant> {
        self.repeat.as_ref().map(|repeat| repeat.next)
    }

    /// Types the key that is held once more if it is time. What was missed while the program was
    /// busy does not come later.
    pub fn repeat(&mut self, now: Instant) {
        if let Some((repeat, period)) = self.repeat.as_mut().zip(self.period)
            && now >= repeat.next
        {
            repeat.next = now + period;
            self.events.push_back(Event::Key(repeat.key));
        }
    }

    /// Only the desktop knows what counts: a key like Shift may do so after it was released.
    fn type_key(&mut self, code: u16, is_pressed: bool) -> Option<Typed> {
        let typed = self.keyboard.press(code, is_pressed, self.layout);
        self.keyboard
            .set_modifiers(self.modifiers.0, self.modifiers.1);
        typed
    }

    fn key(&mut self, code: u16, is_pressed: bool) {
        if !is_pressed {
            self.type_key(code, false);
            if self.repeat.as_ref().is_some_and(|it| it.key.code == code) {
                self.repeat = None;
            }
            return;
        }
        let typed = self.type_key(code, true);
        // With this key, others stand for something, and type nothing.
        let typed = typed.filter(|_| !self.held.logo);
        let scancode = match scancodes(code, true) {
            [Some(scancode), None] => scancode,
            _ => 0,
        };
        let mut key = Key {
            code,
            sign: self.layout.key(scancode)[0],
            typed: typed.unwrap_or_default(),
            held: self.held,
            is_repeated: false,
        };
        self.events.push_back(Event::Key(key));
        key.is_repeated = true;
        // Keys that type nothing, such as Shift, do not repeat.
        let next = Instant::now() + self.delay;
        self.repeat = (typed.is_some() && self.period.is_some()).then_some(Repeat { key, next });
    }

    fn pointer(&mut self, pointer: Pointer) {
        // Only the last of several moves counts.
        if pointer == Pointer::Move
            && let Some(Event::Pointer(Pointer::Move, place, held)) = self.events.back_mut()
        {
            (*place, *held) = (self.place, self.held);
            return;
        }
        let event = Event::Pointer(pointer, self.place, self.held);
        self.events.push_back(event);
    }

    fn press(&mut self, button: u32, time: u32) {
        let (x, y) = self.place;
        let last = self.last_click.filter(|last| {
            last.button == button
                && time.wrapping_sub(last.time) <= SECOND_CLICK_MILLIS
                && (last.place.0 - x).abs() <= CLOSE
                && (last.place.1 - y).abs() <= CLOSE
        });
        let count = last.map_or(1, |last| last.count + 1);
        self.last_click = Some(Click {
            button,
            time,
            place: self.place,
            count,
        });
        self.pointer(Pointer::Press(button, count));
    }

    /// The end of what belongs together about a wheel or a touchpad.
    fn finish_wheel(&mut self) {
        let mut steps = std::mem::take(&mut self.wheel_steps);
        if steps != 0 {
            self.wheel_way = 0.0;
        } else {
            steps = (self.wheel_way / STEP) as i32;
            self.wheel_way -= f64::from(steps) * STEP;
        }
        if steps != 0 {
            self.pointer(Pointer::Wheel(steps));
        }
    }
}

/// The name of the layout in a description of the keys. The desktop makes them from the same
/// tables, so the name is enough.
fn layout_of(description: &str) -> Option<Layout> {
    let (_, name) = description.split_once("name[Group1]")?;
    Layout::from_name(name.split('"').nth(1)?)
}

macro_rules! dispatch {
    ($interface:ty, $event:ty, |$state:ident, $proxy:ident, $value:ident| $body:expr) => {
        impl Dispatch<$interface, ()> for State {
            fn event(
                $state: &mut Self,
                $proxy: &$interface,
                $value: $event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                $body
            }
        }
    };
}

dispatch!(WlRegistry, wl_registry::Event, |state, _registry, event| {
    if let wl_registry::Event::Global {
        name,
        interface,
        version,
    } = event
    {
        state.globals.push((name, interface, version));
    }
});

dispatch!(WlOutput, wl_output::Event, |state, _output, event| {
    match event {
        wl_output::Event::Mode {
            flags,
            width,
            height,
            refresh,
        } => {
            let size = (width, height, refresh / 1000);
            let is_now = flags.into_result().is_ok_and(|it| it.contains(wl_output::Mode::Current));
            if is_now {
                state.screen = (width, height);
                state.next_sizes.insert(0, size);
            } else {
                state.next_sizes.push(size);
            }
        }
        wl_output::Event::Done => state.screen_sizes = std::mem::take(&mut state.next_sizes),
        _ => {}
    }
});

dispatch!(RistuxDescriberV1, ristux_describer_v1::Event, |state, _describer, event| {
    let ristux_describer_v1::Event::Ask { serial, .. } = event;
    state.events.push_back(Event::Asked(serial));
});

dispatch!(XdgWmBase, xdg_wm_base::Event, |_state, base, event| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        base.pong(serial);
    }
});

dispatch!(XdgSurface, xdg_surface::Event, |state, _surface, event| {
    if let xdg_surface::Event::Configure { serial } = event {
        state.configured = Some((serial, state.size));
    }
});

dispatch!(ZwlrLayerSurfaceV1, Placed, |state, _panel, event| {
    match event {
        Placed::Configure {
            serial,
            width,
            height,
        } => {
            state.size = (width.max(1) as i32, height.max(1) as i32);
            state.configured = Some((serial, state.size));
        }
        Placed::Closed => state.events.push_back(Event::Close),
        _ => {}
    }
});

dispatch!(
    XdgToplevel,
    xdg_toplevel::Event,
    |state, _toplevel, event| {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                let has = |wanted: xdg_toplevel::State| {
                    let states = &mut states.as_chunks::<4>().0.iter();
                    states.any(|it| u32::from_ne_bytes(*it) == wanted as u32)
                };
                state.is_fullscreen = has(xdg_toplevel::State::Fullscreen);
                // Without a size, the window chooses it.
                state.size = match (width, height) {
                    (0, _) | (_, 0) => state.own_size,
                    size => size,
                };
                if !state.is_fullscreen && !has(xdg_toplevel::State::Maximized) {
                    state.own_size = state.size;
                }
            }
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                let own = &mut state.own_size;
                if width > 0 && height > 0 {
                    *own = (own.0.min(width), own.1.min(height));
                }
            }
            xdg_toplevel::Event::Close => state.events.push_back(Event::Close),
            _ => {}
        }
    }
);

dispatch!(WlBuffer, wl_buffer::Event, |state, buffer, event| {
    if let wl_buffer::Event::Release = event {
        state.busy.retain(|busy| busy != buffer);
    }
});

dispatch!(WlCallback, wl_callback::Event, |state, _callback, event| {
    if let wl_callback::Event::Done { .. } = event {
        state.waits_for_frame = false;
    }
});

dispatch!(WlKeyboard, wl_keyboard::Event, |state, _keyboard, event| {
    match event {
        wl_keyboard::Event::Keymap { fd, size, .. } => {
            let mut bytes = vec![0; size.min(MOST_KEYMAP) as usize];
            let is_read = File::from(fd).read_exact_at(&mut bytes, 0).is_ok();
            let layout = layout_of(&String::from_utf8_lossy(&bytes));
            state.layout = layout.filter(|_| is_read).unwrap_or(state.layout);
        }
        wl_keyboard::Event::Enter { serial, .. } => {
            state.serial = serial;
            state.has_focus = true;
            state.events.push_back(Event::Focus(true));
        }
        wl_keyboard::Event::Leave { .. } => {
            state.has_focus = false;
            state.repeat = None;
            state.held = Held::default();
            state.events.push_back(Event::Focus(false));
        }
        wl_keyboard::Event::Key {
            serial,
            key,
            state: WEnum::Value(pressed),
            ..
        } => {
            state.serial = serial;
            state.key(key as u16, pressed == KeyState::Pressed);
        }
        wl_keyboard::Event::Modifiers {
            mods_depressed,
            mods_latched,
            mods_locked,
            ..
        } => {
            let held = mods_depressed | mods_latched;
            let has = |mask: u32| held & mask != 0;
            state.held = Held {
                shift: has(1),
                ctrl: has(4),
                alt: has(8),
                logo: has(64),
            };
            state.modifiers = (held, mods_locked);
            state.keyboard.set_modifiers(held, mods_locked);
        }
        wl_keyboard::Event::RepeatInfo { rate, delay } => {
            state.delay = Duration::from_millis(u64::try_from(delay).unwrap_or(0));
            let rate = u32::try_from(rate).ok().filter(|rate| *rate > 0);
            state.period = rate.map(|rate| Duration::from_secs(1) / rate);
        }
        _ => {}
    }
});

dispatch!(WlPointer, wl_pointer::Event, |state, _pointer, event| {
    match &event {
        wl_pointer::Event::Enter { serial, .. } => {
            state.entered = Some(*serial);
            state.tell_shape();
        }
        wl_pointer::Event::Leave { .. } => state.entered = None,
        _ => {}
    }
    match event {
        wl_pointer::Event::Enter {
            surface_x,
            surface_y,
            ..
        }
        | wl_pointer::Event::Motion {
            surface_x,
            surface_y,
            ..
        } => {
            state.place = (surface_x, surface_y);
            state.pointer(Pointer::Move);
        }
        wl_pointer::Event::Leave { .. } => state.pointer(Pointer::Leave),
        wl_pointer::Event::Button {
            serial,
            time,
            button,
            state: WEnum::Value(pressed),
        } => {
            state.serial = serial;
            match pressed {
                ButtonState::Pressed => state.press(button, time),
                _ => state.pointer(Pointer::Release(button)),
            }
        }
        wl_pointer::Event::Axis {
            axis: WEnum::Value(Axis::VerticalScroll),
            value,
            ..
        } => state.wheel_way += value,
        wl_pointer::Event::AxisDiscrete {
            axis: WEnum::Value(Axis::VerticalScroll),
            discrete,
        } => state.wheel_steps += discrete,
        wl_pointer::Event::AxisStop { .. } => state.wheel_way = 0.0,
        wl_pointer::Event::Frame => state.finish_wheel(),
        _ => {}
    }
});

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WpCursorShapeManagerV1);
delegate_noop!(State: WpCursorShapeDeviceV1);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ZxdgDecorationManagerV1);
delegate_noop!(State: ZwpIdleInhibitManagerV1);
delegate_noop!(State: ZwpIdleInhibitorV1);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore ZxdgToplevelDecorationV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_type_and_repeat() {
        let mut state = State::new((100, 100));
        state.layout = layout_of("x {\n name[Group1] = \"es\";\n}").unwrap();
        state.period = Some(Duration::from_millis(40));
        state.key(39, true);
        let typed = |state: &mut State| match state.events.pop_front() {
            Some(Event::Key(key)) => (key.typed.as_bytes().to_vec(), key.sign, key.is_repeated),
            other => panic!("{other:?}"),
        };
        assert_eq!(typed(&mut state), ("ñ".into(), 'ñ', false));
        let now = Instant::now();
        state.repeat(now);
        assert!(state.events.is_empty());
        state.repeat(now + Duration::from_secs(1));
        assert_eq!(typed(&mut state), ("ñ".into(), 'ñ', true));
        state.key(39, false);
        assert!(state.next_repeat().is_none());
        state.key(42, true);
        assert_eq!(typed(&mut state).0, b"");
        assert!(state.next_repeat().is_none());
        // Shift may wait for the next key.
        state.modifiers = (1, 0);
        state.key(42, false);
        state.key(39, true);
        assert_eq!(typed(&mut state).0, "Ñ".as_bytes());
    }

    #[test]
    fn clicks_and_wheels_are_counted() {
        let mut state = State::new((100, 100));
        for (time, x) in [(100, 5.0), (300, 6.0), (600, 50.0), (1200, 50.0)] {
            state.place.0 = x;
            state.press(crate::LEFT_BUTTON, time);
        }
        let counts: Vec<u32> = state
            .events
            .drain(..)
            .filter_map(|event| match event {
                Event::Pointer(Pointer::Press(_, count), ..) => Some(count),
                _ => None,
            })
            .collect();
        assert_eq!(counts, [1, 2, 1, 1]);
        state.wheel_steps = -2;
        state.wheel_way = -30.0;
        state.finish_wheel();
        state.wheel_way = 20.0;
        state.finish_wheel();
        let wheels: Vec<Pointer> = state
            .events
            .drain(..)
            .filter_map(|event| match event {
                Event::Pointer(pointer, ..) => Some(pointer),
                _ => None,
            })
            .collect();
        assert_eq!(wheels, [Pointer::Wheel(-2), Pointer::Wheel(1)]);
    }
}
