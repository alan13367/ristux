//! `desktop`: the compositor. It shows the windows of programs, and gives them the keyboard and
//! the mouse. `seat` starts it.
//!
//! `desktop [PROGRAM [ARGUMENT...]]` ends together with that program, with its status.

mod clipboard;
mod control;
mod describers;
mod desktop;
mod devices;
mod graphics;
mod input;
mod keymap;
mod lists;
mod magnifier;
mod pager;
mod panels;
mod pull;
mod screen;
mod session;
mod shell;
mod sizes;
mod spaces;
mod surfaces;
mod system;
mod theme;

use std::{
    env,
    error::Error,
    ffi::OsString,
    io,
    ops::Range,
    os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd},
    process::ExitCode,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use wayland_server::{
    Client, Display, ListeningSocket,
    backend::{ClientData, ClientId, DisconnectReason},
};

use ristux_drawing::{geometry, paint, pixels, text};
use ristux_gpu::{Device as Gpu, GpuPainter};
use ristux_settings::Watcher;

use crate::{
    control::Control,
    desktop::{Desktop, Shot},
    devices::Device,
    geometry::{Point, Rect},
    paint::{CpuPainter, Item, Painter, Picture},
    screen::Screen,
    session::{Given, Session, Wish},
    sizes::Sizes,
};

/// What opens with Ctrl+Alt+T.
const TERMINAL: &str = "/bin/terminal";

/// The other end of a connection.
pub struct Program {
    /// The desktop has started it, and it may see the windows of others.
    is_trusted: bool,
    /// It asks for the password while the screen is locked.
    is_locker: bool,
}

impl Program {
    pub fn is_trusted(client: &Client) -> bool {
        let program = client.get_data::<Self>();
        program.is_some_and(|program| program.is_trusted)
    }

    pub fn is_locker(client: &Client) -> bool {
        let program = client.get_data::<Self>();
        program.is_some_and(|program| program.is_locker)
    }
}

impl ClientData for Program {
    fn initialized(&self, _: ClientId) {}

    fn disconnected(&self, _: ClientId, reason: DisconnectReason) {
        if let DisconnectReason::ProtocolError(error) = reason {
            eprintln!("desktop: a program was stopped: {error}");
        }
    }
}

/// A socket to `seat`, whose number is in a variable.
fn socket(name: &str) -> Result<OwnedFd, Box<dyn Error>> {
    let number: i32 = env::var(name)
        .ok()
        .and_then(|number| number.parse().ok())
        .filter(|number| *number > 2)
        .ok_or("this has to be started by `seat`")?;
    // SAFETY: `seat` has opened it for this program, and nothing else here knows the number.
    let socket = unsafe {
        if libc::fcntl(number, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error().into());
        }
        OwnedFd::from_raw_fd(number)
    };
    Ok(socket)
}

/// Adds files to wait for, and returns their numbers.
fn add<'a>(
    files: &mut Vec<BorrowedFd<'a>>,
    new: impl IntoIterator<Item = BorrowedFd<'a>>,
) -> Range<usize> {
    let first = files.len();
    files.extend(new);
    first..files.len()
}

/// The GPU draws if there is one. The desktop looks the same without it.
fn painter() -> (Box<dyn Painter>, Option<Arc<Gpu>>) {
    // To compare both, or if the GPU makes mistakes
    let wanted = env::var("RISTUX_PAINTER").ok();
    let on_gpu = || {
        let device = Gpu::open()?;
        let mut painter = GpuPainter::new(&device)?;
        if wanted.as_deref() == Some("hangs") {
            painter.hang_after(50, 2);
        }
        io::Result::Ok((device, painter))
    };
    if wanted.as_deref() == Some("cpu") {
        return (Box::new(CpuPainter), None);
    }
    match on_gpu() {
        Ok((device, painter)) => {
            painter.share_pictures();
            (Box::new(painter), Some(device))
        }
        Err(error) => {
            if error.kind() != io::ErrorKind::NotFound {
                eprintln!("desktop: the processor draws, without the GPU: {error}");
            }
            (Box::new(CpuPainter), None)
        }
    }
}

fn run(command: &[OsString]) -> Result<u8, Box<dyn Error>> {
    let seat = socket("RISTUX_SEAT")?;
    let unlock = socket("RISTUX_UNLOCK").ok();
    // The screen comes first.
    system::wait(&[seat.as_fd()], Some(5000))?;
    let (name, file) = system::receive_file(&seat)?.ok_or("`seat` has sent nothing")?;
    if name != "screen" {
        return Err("`seat` has not sent the screen".into());
    }
    let (mut painter, device) = painter();
    let mut screen = Screen::new(file, device.clone())?;
    let mut display = Display::<Desktop>::new()?;
    let mut size = (screen.width, screen.height);
    let mut desktop = Desktop::new(&display.handle(), size, screen.rate);
    desktop.screen_sizes.clone_from(&screen.sizes);
    if let Some(device) = device.filter(|_| screen.is_on_gpu()) {
        desktop.offer_graphics(&device);
    }
    let listener = ListeningSocket::bind_auto("wayland", 0..32)?;
    // SAFETY: no other thread is running yet.
    unsafe {
        env::set_var(
            "WAYLAND_DISPLAY",
            listener.socket_name().unwrap_or_default(),
        );
        env::remove_var("RISTUX_SEAT");
        env::remove_var("RISTUX_UNLOCK");
    }
    // Nobody has logged in yet, so nothing but the program for that may start.
    let is_login = env::var_os("RISTUX_LOGIN").is_some();
    let watcher = Watcher::new(&ristux_settings::path()).ok();
    desktop.apply_settings(ristux_settings::Desktop::read());
    let mut sizes = Sizes::new(screen.size(), &desktop.settings);
    let mut handle = display.handle();
    let handle = &mut handle;
    let (mut session, program) = match command {
        [] => {
            // Without it, everything goes where the errors of `seat` go.
            if let Ok(log) = session::open_log() {
                system::redirect_output(&log)?;
            }
            let notices = listener.socket_name().and_then(|name| {
                let result = session::open_notices(name);
                let complain = |error: &_| eprintln!("desktop: no messages: {error}");
                result.inspect_err(complain).ok()
            });
            (Some(Session::new(notices, unlock)), None)
        }
        command => {
            let given = Given {
                display: Some(handle),
                ..Given::default()
            };
            (None, Some(session::start(command, given)?))
        }
    };
    // Without a session there is nobody who could be asked, and before the login nobody may ask.
    let mut control = match (&session, listener.socket_name()) {
        (Some(_), Some(name)) if !is_login => Control::open(name)
            .inspect_err(|error| eprintln!("desktop: no program can use the screen: {error}"))
            .ok(),
        _ => None,
    };
    let mut devices: Vec<Device> = Vec::new();
    let mut inputs = Vec::new();
    // The screen in its real size, while a part of it is shown larger.
    let mut whole: Option<Picture> = None;
    // That part, if the processor cannot write to the screen.
    let mut enlarged: Option<Rc<Picture>> = None;
    // Somebody waits for the time of the next picture, and there is nothing new for it yet.
    let mut wants_time = false;
    // How long the last pictures took to draw, more or less.
    let mut effort = Duration::ZERO;

    while !desktop.is_over {
        if std::mem::take(&mut desktop.wants_terminal)
            && !is_login
            && let Err(error) = session::start(&[TERMINAL.into()], Given::default())
        {
            eprintln!("desktop: {TERMINAL}: {error}");
        }
        for command in desktop.wants_commands.drain(..).filter(|_| !is_login) {
            let words = ["/bin/sh", "-c", &command].map(OsString::from);
            if let Err(error) = session::start(&words, Given::default()) {
                eprintln!("desktop: {command}: {error}");
            }
        }
        if let Some(wanted) = sizes.next(&desktop.settings, Instant::now()) {
            match screen.change(wanted) {
                Ok(()) => {
                    size = (screen.width, screen.height);
                    whole = None;
                    desktop.use_size(size, screen.rate);
                }
                Err(error) => eprintln!("desktop: the size {wanted}: {error}"),
            }
        }
        desktop.arrange_tiles();
        let mut next = None;
        if let Some(session) = &mut session {
            session.choose_panels(desktop.settings.panels.each_ref().map(|it| it.is_shown));
            if std::mem::take(&mut desktop.wants_launcher) {
                session.toggle_launcher(handle);
            }
            if let Some(shot) = desktop.wants_shot.take() {
                let part = match shot {
                    Shot::Part => None,
                    Shot::Screen => Some(Rect::new(0, 0, size.0, size.1)),
                    Shot::Window => desktop.active_area(),
                };
                let is_wanted = part.is_some() || shot == Shot::Part;
                let picture = is_wanted.then(|| desktop.picture(&mut *painter));
                if let Some(picture) = picture
                    && let Err(error) = session.take_picture(handle, &picture, part)
                {
                    eprintln!("desktop: no picture of the screen: {error}");
                }
            }
            let lock_at = desktop.lock_at().filter(|_| session.can_lock());
            desktop.wants_lock |= lock_at.is_some_and(|at| at <= Instant::now());
            if std::mem::take(&mut desktop.wants_lock) && session.can_lock() {
                desktop.lock();
                session.lock();
            }
            // The time may only have come for this.
            let lock_at = lock_at.filter(|_| !desktop.is_locked);
            next = session.tend(handle).into_iter().chain(lock_at).min();
        }
        next = next.into_iter().chain(sizes.end()).min();
        if let Some(control) = &mut control {
            let own = control.tend(&mut desktop, &mut *painter);
            next = next.into_iter().chain(own).min();
        }
        let area = Rect::new(0, 0, size.0, size.1);
        // What other programs send until then is in the same picture. The processor may take longer than
        // there is time, so it always starts at once.
        let start = screen.last_moment() - effort;
        let can_wait = screen.is_on_gpu() && Instant::now() < start;
        if desktop.wants_frame && !screen.is_busy() && can_wait {
            next = next.into_iter().chain([start]).min();
        } else if desktop.wants_frame
            && !screen.is_busy()
            && let Some((items, mut damage)) = desktop.next_picture(area)
        {
            let start = Instant::now();
            wants_time = damage.is_empty();
            if wants_time {
                // Somebody only wants to know the time of the next picture.
            } else if desktop.zoom > 1 {
                let whole = whole.get_or_insert_with(|| Picture::new(size.0, size.1));
                painter.paint(&mut whole.canvas(), &items, &damage);
                damage.add(area);
                let place = desktop.pointer.place();
                let (mut canvas, parts) = screen.canvas(&damage);
                if canvas.place.is_some() {
                    let enlarged = enlarged.get_or_insert_with(|| {
                        let mut picture = Picture::new(size.0, size.1);
                        picture.is_opaque = true;
                        Rc::new(picture)
                    });
                    if let Some(picture) = Rc::get_mut(enlarged) {
                        magnifier::magnify(whole, &mut picture.canvas(), place, desktop.zoom);
                    }
                    let item = Item::picture(enlarged, Point::default());
                    painter.paint(&mut canvas, &[item], &parts);
                } else {
                    magnifier::magnify(whole, &mut canvas, place, desktop.zoom);
                }
            } else {
                (whole, enlarged) = (None, None);
                let (mut canvas, parts) = screen.canvas(&damage);
                painter.paint(&mut canvas, &items, &parts);
            }
            if painter.is_broken() && screen.is_on_gpu() {
                // The processor draws from now on, and all of it again.
                screen.leave_gpu()?;
                desktop.end_graphics();
                damage.add(area);
                let (mut canvas, parts) = screen.canvas(&damage);
                painter.paint(&mut canvas, &items, &parts);
                desktop.draw_all();
            }
            if !wants_time {
                effort = start.elapsed().max(effort * 7 / 8);
                screen.show(&damage)?;
            }
        }
        if wants_time && !screen.is_busy() {
            let last = screen.last_moment();
            if Instant::now() < last {
                next = next.into_iter().chain([last]).min();
            } else {
                screen.show(&geometry::Region::default())?;
                wants_time = false;
            }
        }
        desktop.tell_lists();
        desktop.tell_pagers();
        // A program that does not read loses its connection, and nothing else happens.
        let _ = display.flush_clients();

        let mut files = vec![
            display.as_fd(),
            listener.as_fd(),
            screen.as_fd(),
            seat.as_fd(),
        ];
        let of_program = add(&mut files, program.iter().map(|program| program.end()));
        let of_settings = add(&mut files, watcher.iter().map(|watcher| watcher.as_fd()));
        let of_session = add(
            &mut files,
            session.iter().flat_map(|session| session.files()),
        );
        let of_control = add(&mut files, control.iter().flat_map(Control::files));
        let of_devices = add(&mut files, devices.iter().map(|device| device.as_fd()));
        let of_pictures = add(&mut files, desktop.unfinished());
        let timeout = next.map(|next| {
            let rest = next.saturating_duration_since(Instant::now());
            // Rounded up, so that it is not asked for again and again at the end.
            rest.as_millis() as u32 + 1
        });
        let ready = system::wait(&files, timeout)?;

        if ready[2] && screen.read() {
            desktop.is_shown();
        }
        let mut is_ready = ready[of_devices].iter();
        devices.retain_mut(|device| is_ready.next() != Some(&true) || device.read(&mut inputs));
        for (time, input) in inputs.drain(..) {
            let is_used = control
                .as_mut()
                .is_some_and(|control| control.is_stopped_by(&mut desktop, input));
            if !is_used {
                desktop.input(time, desktop.adjusted(input));
            }
        }
        if ready[3] {
            match system::receive_file(&seat) {
                Ok(Some((_, file))) => devices.push(Device::new(file)),
                // `seat` is gone, and so are the screen and all devices.
                Ok(None) => return Err("`seat` has ended".into()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        if ready[1] {
            while let Some(stream) = listener.accept()? {
                let program = Arc::new(Program {
                    is_trusted: false,
                    is_locker: false,
                });
                let _ = display.handle().insert_client(stream, program);
            }
        }
        if ready[of_pictures].contains(&true) {
            desktop.go_on();
        }
        if ready[0] {
            display.dispatch_clients(&mut desktop)?;
        }
        if ready[of_settings].contains(&true) {
            watcher.iter().for_each(Watcher::clear);
            desktop.apply_settings(ristux_settings::Desktop::read());
        }
        let of_session = &ready[of_session];
        if let Some(session) = session.as_mut().filter(|_| of_session.contains(&true)) {
            for wish in session.look(of_session, handle) {
                match wish {
                    Wish::Launcher => desktop.wants_launcher = true,
                    Wish::Task(task) => {
                        if let Err(error) = session.start_task(handle, task) {
                            eprintln!("desktop: /bin/assistant: {error}");
                        }
                    }
                    Wish::Lock => desktop.wants_lock = true,
                    Wish::Unlocked => desktop.unlock(),
                    Wish::LogOut => desktop.is_over = true,
                    Wish::PowerOff => system::send(&seat, b"power-off")?,
                    Wish::Restart => system::send(&seat, b"restart")?,
                }
            }
        }
        let of_control = &ready[of_control];
        if let Some(control) = control.as_mut().filter(|_| of_control.contains(&true)) {
            control.look(of_control, &mut desktop, handle);
        }
        if ready[of_program].contains(&true) {
            return Ok(program.map_or(1, |mut program| program.status()));
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    let command: Vec<OsString> = env::args_os().skip(1).collect();
    match run(&command) {
        Ok(status) => ExitCode::from(status),
        Err(error) => {
            eprintln!("desktop: {error}");
            ExitCode::FAILURE
        }
    }
}
