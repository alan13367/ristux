//! Plays in a thread of its own, so that a busy window causes no gaps.

use ristux_language::tr;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{Receiver, Sender, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    clock::Clock,
    track::{About, Pictures, Track},
};

const RESET: u32 = 0x5000;
const SYNC: u32 = 0x5001;
const SPEED: u32 = 0xc004_5002;
const FORMAT: u32 = 0xc004_5005;
const CHANNELS: u32 = 0xc004_5006;
const OUTPUT_ROOM: u32 = 0x8010_500c;
/// 32 bits with a sign, the lowest byte first.
const S32: i32 = 0x1000;
/// Of a frame with two channels.
const FRAME: usize = 8;

/// So many seconds are ahead of what is heard, if there are no speakers.
const AHEAD: f64 = 0.1;

/// The speakers, with the rate of one file.
pub struct Output {
    speakers: Speakers,
    rate: u32,
    bytes: Vec<u8>,
}

enum Speakers {
    Real(File),
    /// Films go on without any. This is when everything so far would have been heard.
    Missing(Instant),
}

fn ask<T>(file: &File, request: u32, value: &mut T) -> io::Result<()> {
    // SAFETY: all requests here read or write a value of the size of this one.
    match unsafe { libc::ioctl(file.as_raw_fd(), request as _, value as *mut T) } {
        0.. => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

impl Output {
    pub fn new(rate: u32) -> io::Result<Self> {
        let file = OpenOptions::new().write(true).open("/dev/dsp");
        let file = file.map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => io::Error::other(tr!("this computer has no sound card")),
            _ => error,
        })?;
        for (request, wanted) in [(FORMAT, S32), (CHANNELS, 2), (SPEED, rate as i32)] {
            let mut value = wanted;
            ask(&file, request, &mut value)?;
            if value != wanted {
                return Err(io::Error::other(tr!(
                    "the sound card does not know this format"
                )));
            }
        }
        Ok(Self {
            speakers: Speakers::Real(file),
            rate,
            bytes: Vec::new(),
        })
    }

    /// Takes as long as speakers, but nothing is heard.
    fn silent(rate: u32) -> Self {
        Self {
            speakers: Speakers::Missing(Instant::now()),
            rate,
            bytes: Vec::new(),
        }
    }

    /// Waits until there is room for everything.
    pub fn play(&mut self, pairs: &[[f32; 2]]) -> io::Result<()> {
        let file = match &mut self.speakers {
            Speakers::Real(file) => file,
            Speakers::Missing(end) => {
                let length = pairs.len() as f64 / f64::from(self.rate);
                *end = (*end).max(Instant::now()) + Duration::from_secs_f64(length);
                let ahead = end.saturating_duration_since(Instant::now());
                thread::sleep(ahead.saturating_sub(Duration::from_secs_f64(AHEAD)));
                return Ok(());
            }
        };
        self.bytes.clear();
        let values = pairs.iter().flatten();
        // Too loud values stay at the highest one.
        let values = values.map(|value| (f64::from(*value) * 2_147_483_647.0) as i32);
        self.bytes.extend(values.flat_map(i32::to_le_bytes));
        file.write_all(&self.bytes)
    }

    /// How many seconds were written, but not heard yet.
    fn waiting(&self) -> f64 {
        let file = match &self.speakers {
            Speakers::Real(file) => file,
            Speakers::Missing(end) => {
                return end.saturating_duration_since(Instant::now()).as_secs_f64();
            }
        };
        // How many parts are free, how many there are, their size, and the free bytes.
        let mut room = [0_i32; 4];
        if ask(file, OUTPUT_ROOM, &mut room).is_err() {
            return 0.0;
        }
        let all = i64::from(room[1]) * i64::from(room[2]);
        let bytes = (all - i64::from(room[3])).max(0);
        bytes as f64 / FRAME as f64 / f64::from(self.rate)
    }

    /// Everything that was not heard yet is forgotten.
    fn stop(&mut self) {
        match &mut self.speakers {
            Speakers::Real(file) => drop(ask(file, RESET, &mut 0_i32)),
            Speakers::Missing(end) => *end = Instant::now(),
        }
    }

    /// Waits until everything was heard.
    pub fn finish(&self) -> io::Result<()> {
        match &self.speakers {
            Speakers::Real(file) => ask(file, SYNC, &mut 0_i32),
            Speakers::Missing(end) => {
                thread::sleep(end.saturating_duration_since(Instant::now()));
                Ok(())
            }
        }
    }
}

enum Command {
    Open(PathBuf),
    Play(bool),
    Seek(f64),
}

/// What the window shows.
#[derive(Clone, Default)]
pub struct State {
    pub about: Option<Arc<About>>,
    pub position: f64,
    pub is_playing: bool,
    /// The file was played until its end.
    pub has_ended: bool,
    pub problem: Option<String>,
}

pub struct Engine {
    commands: Sender<Command>,
    state: Arc<Mutex<State>>,
    bell: UnixStream,
    ring: UnixStream,
    /// What the pictures of a film follow
    pub clock: Arc<Clock>,
}

impl Engine {
    pub fn new() -> io::Result<Self> {
        let (bell, ring) = UnixStream::pair()?;
        bell.set_nonblocking(true)?;
        ring.set_nonblocking(true)?;
        let (commands, orders) = channel();
        let state = Arc::new(Mutex::new(State::default()));
        let clock = Arc::new(Clock::default());
        let other = ring.try_clone()?;
        let mut worker = Worker {
            clock: Arc::clone(&clock),
            orders,
            state: Arc::clone(&state),
            bell: ring,
            track: None,
            output: None,
            is_playing: false,
        };
        thread::Builder::new().spawn(move || worker.run())?;
        Ok(Self {
            commands,
            state,
            bell,
            ring: other,
            clock,
        })
    }

    /// Lets another thread say what is wrong.
    pub fn complainer(&self) -> io::Result<impl Fn(String) + Send + 'static> {
        let state = Arc::clone(&self.state);
        let bell = self.ring.try_clone()?;
        Ok(move |problem| {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.problem = Some(problem);
            let _ = (&bell).write(&[1]);
        })
    }

    // The thread only ends with the program, so it always hears this.

    pub fn open(&self, path: &Path) {
        let _ = self.commands.send(Command::Open(path.into()));
    }

    pub fn play(&self, plays: bool) {
        let _ = self.commands.send(Command::Play(plays));
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.commands.send(Command::Seek(seconds));
    }

    /// Can be read when there is something new.
    pub fn bell(&self) -> BorrowedFd<'_> {
        self.bell.as_fd()
    }

    pub fn state(&self) -> State {
        let mut bytes = [0; 64];
        while (&self.bell).read(&mut bytes).is_ok_and(|len| len > 0) {}
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.clone()
    }
}

struct Worker {
    clock: Arc<Clock>,
    orders: Receiver<Command>,
    state: Arc<Mutex<State>>,
    bell: UnixStream,
    track: Option<Track>,
    output: Option<Output>,
    is_playing: bool,
}

impl Worker {
    fn change(&self, change: impl FnOnce(&mut State)) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let before = (state.position as i64, state.is_playing, state.has_ended);
        change(&mut state);
        let after = (state.position as i64, state.is_playing, state.has_ended);
        // The window only shows seconds. If the bell is full, it rings already.
        if before != after || state.position == 0.0 || state.problem.is_some() {
            let _ = (&self.bell).write(&[1]);
        }
    }

    fn run(&mut self) {
        loop {
            let order = match self.is_playing {
                true => match self.orders.try_recv() {
                    Ok(order) => Some(order),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => return,
                },
                false => match self.orders.recv() {
                    Ok(order) => Some(order),
                    Err(_) => return,
                },
            };
            let result = match order {
                Some(order) => self.obey(order),
                None => self.go_on(),
            };
            if let Err(error) = result {
                self.fail(error.to_string());
            }
        }
    }

    fn fail(&mut self, problem: String) {
        self.is_playing = false;
        self.output = None;
        self.clock.stop(self.clock.now().position);
        self.change(|state| {
            state.is_playing = false;
            state.problem = Some(problem);
        });
    }

    fn obey(&mut self, order: Command) -> Result<(), Box<dyn std::error::Error>> {
        match order {
            Command::Open(path) => {
                if let Some(output) = &mut self.output {
                    output.stop();
                }
                self.track = None;
                self.clock.begin();
                self.change(|state| *state = State::default());
                let mut track = Track::open(&path)?;
                let about = Arc::new(std::mem::take(&mut track.about));
                // The track needs to know its end.
                track.about.length = about.length;
                track.about.film = about.film;
                self.track = Some(track);
                self.is_playing = true;
                self.change(|state| {
                    state.about = Some(about);
                    state.is_playing = true;
                });
                self.write()?;
            }
            Command::Play(plays) if plays != self.is_playing && self.track.is_some() => {
                self.is_playing = plays;
                if !plays {
                    // What was not heard yet comes again later.
                    let mut output = self.output.take();
                    let waiting = output.as_ref().map_or(0.0, Output::waiting);
                    if let Some(output) = &mut output {
                        output.stop();
                    }
                    if let Some(track) = &mut self.track {
                        let position = (track.position - waiting).max(0.0);
                        self.clock.stop(position);
                        track.seek(position)?;
                    }
                }
                self.change(|state| {
                    state.is_playing = plays;
                    state.problem = None;
                    state.has_ended = false;
                });
            }
            Command::Play(_) => {}
            Command::Seek(seconds) => {
                if let Some(output) = &mut self.output {
                    output.stop();
                }
                if let Some(track) = &mut self.track {
                    track.seek(seconds)?;
                    let position = track.position;
                    self.clock.jump(position);
                    self.change(|state| {
                        state.position = position;
                        state.has_ended = false;
                    });
                }
            }
        }
        Ok(())
    }

    /// Plays what was read last.
    fn write(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(track) = &mut self.track else {
            return Ok(());
        };
        if self.output.as_ref().is_none_or(|it| it.rate != track.rate) {
            let is_film = matches!(track.about.film, Pictures::Known(..));
            self.output = Some(match Output::new(track.rate) {
                // There may be no sound card at all.
                Err(_) if is_film => Output::silent(track.rate),
                output => output?,
            });
        }
        if let Some(output) = &mut self.output {
            if matches!(track.about.film, Pictures::Known(..)) {
                self.clock.wait();
            }
            output.play(track.pairs())?;
            track.position += track.pairs().len() as f64 / f64::from(track.rate);
            let position = (track.position - output.waiting()).max(0.0);
            self.clock.hear(position);
            self.change(|state| state.position = position);
        }
        Ok(())
    }

    fn go_on(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(track) = &mut self.track else {
            self.is_playing = false;
            return Ok(());
        };
        if !track.read()?.is_empty() {
            return self.write();
        }
        if let Some(output) = &self.output {
            output.finish()?;
        }
        // It can be played again from its start.
        track.seek(0.0)?;
        self.is_playing = false;
        self.clock.stop(self.clock.now().position);
        self.change(|state| {
            state.is_playing = false;
            state.has_ended = true;
        });
        Ok(())
    }
}
