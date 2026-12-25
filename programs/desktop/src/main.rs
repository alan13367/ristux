//! `desktop`: the compositor. It shows the windows of programs, and gives them the keyboard and
//! the mouse. `seat` starts it.
//!
//! `desktop [PROGRAM [ARGUMENT...]]` ends together with that program, with its status.

mod clipboard;
mod desktop;
mod devices;
mod input;
mod keymap;
mod screen;
mod shell;
mod surfaces;
mod system;
mod theme;

use std::{
    env,
    error::Error,
    ffi::OsString,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, FromRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Command, ExitCode},
    sync::Arc,
    thread,
};

use wayland_server::{
    Display, ListeningSocket,
    backend::{ClientData, ClientId, DisconnectReason},
};

use ristux_drawing::{geometry, paint, text};

use crate::{desktop::Desktop, devices::Device, paint::CpuPainter, screen::Screen};

/// What opens with Ctrl+Alt+T, and when the desktop starts.
const TERMINAL: &str = "/bin/terminal";

struct Program;

impl ClientData for Program {
    fn initialized(&self, _: ClientId) {}

    fn disconnected(&self, _: ClientId, reason: DisconnectReason) {
        if let DisconnectReason::ProtocolError(error) = reason {
            eprintln!("desktop: a program was stopped: {error}");
        }
    }
}

/// The socket to `seat`.
fn seat() -> Result<OwnedFd, Box<dyn Error>> {
    let number: i32 = env::var("RISTUX_SEAT")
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

/// Starts a program that finds this desktop, and gives something to read from when it has ended.
fn start(command: &[OsString]) -> io::Result<UnixStream> {
    let (ours, mut theirs) = UnixStream::pair()?;
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        .process_group(0)
        .spawn()?;
    thread::spawn(move || {
        let status = child.wait().ok().and_then(|status| status.code());
        let _ = theirs.write_all(&[status.unwrap_or(1) as u8]);
    });
    Ok(ours)
}

fn run(command: &[OsString]) -> Result<u8, Box<dyn Error>> {
    let seat = seat()?;
    // The screen comes first.
    system::wait(&[seat.as_fd()], Some(5000))?;
    let (name, file) = system::receive_file(&seat)?.ok_or("`seat` has sent nothing")?;
    if name != "screen" {
        return Err("`seat` has not sent the screen".into());
    }
    let mut screen = Screen::new(file)?;
    let mut display = Display::<Desktop>::new()?;
    let size = (screen.width, screen.height);
    let mut desktop = Desktop::new(&display.handle(), size, screen.rate);
    let listener = ListeningSocket::bind_auto("wayland", 0..32)?;
    // SAFETY: no other thread is running yet.
    unsafe {
        env::set_var(
            "WAYLAND_DISPLAY",
            listener.socket_name().unwrap_or_default(),
        );
        env::remove_var("RISTUX_SEAT");
    }
    let mut program = match command {
        [] => {
            desktop.wants_terminal = true;
            None
        }
        command => Some(start(command)?),
    };
    let mut devices: Vec<Device> = Vec::new();
    let mut inputs = Vec::new();
    let mut painter = CpuPainter;

    while !desktop.is_over {
        if std::mem::take(&mut desktop.wants_terminal)
            && let Err(error) = start(&[TERMINAL.into()])
        {
            eprintln!("desktop: {TERMINAL}: {error}");
        }
        if desktop.wants_frame
            && !screen.is_busy()
            && let Some(damage) = desktop.draw(&mut screen.canvas(), &mut painter)
        {
            screen.show(&damage)?;
        }
        // A program that does not read loses its connection, and nothing else happens.
        let _ = display.flush_clients();

        let mut files = vec![
            display.as_fd(),
            listener.as_fd(),
            screen.as_fd(),
            seat.as_fd(),
        ];
        files.extend(program.as_ref().map(|program| program.as_fd()));
        let count = files.len();
        files.extend(devices.iter().map(|device| device.as_fd()));
        let ready = system::wait(&files, None)?;

        if ready[2] && screen.read() {
            desktop.is_shown();
        }
        let mut number = count;
        devices.retain_mut(|device| {
            number += 1;
            !ready[number - 1] || device.read(&mut inputs)
        });
        for (time, input) in inputs.drain(..) {
            desktop.input(time, input);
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
                let _ = display.handle().insert_client(stream, Arc::new(Program));
            }
        }
        if ready[0] {
            display.dispatch_clients(&mut desktop)?;
        }
        if count > 4 && ready[4] {
            let mut status = [1];
            let _ = program.take().map(|mut program| program.read(&mut status));
            return Ok(status[0]);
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
