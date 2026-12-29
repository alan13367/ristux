//! Shows the pictures of a film in time with the sound.
//!
//! One thread decodes some pictures ahead, and another one shows them. The sound says when: a
//! picture that is late is left out, and never the other way round.

use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::Duration,
};

use ristux_gpu::{Buffer, Colors, Device, Film, FilmPainter};
use ristux_toolkit::{
    drawing::{
        geometry::Rect,
        pixels::{Place, Tiles},
    },
    window::{Inlay, Shown, watch},
};
use ristux_video::{Frame, Reader};

use crate::clock::Clock;

/// Pictures between the two threads, and those that wait for their time
const SENT: usize = 2;
const WAITING: usize = 3;
/// One that the desktop shows, one that it takes next, and one to draw into
const TARGETS: usize = 3;
/// A picture may come so many seconds early, and is only left out if the next one is late by this.
const EARLY: f64 = 0.004;
/// While nobody sees the window, the desktop takes no pictures, and those that are so late go.
const HIDDEN: f64 = 0.1;
type News = Result<(f64, Frame), String>;

/// Decodes a film from some moment on, until nobody wants its pictures any more.
fn decode(
    path: &Path,
    start: f64,
    send: &mut impl FnMut(News) -> bool,
    is_over: &AtomicBool,
) -> Result<(), Box<dyn Error>> {
    let mut reader = Reader::open(path)?;
    if start > 0.0 {
        reader.seek(start);
    }
    // The picture of that moment is the last one before it.
    let mut before = None;
    let mut goes_on = true;
    while goes_on && !is_over.load(Ordering::Relaxed) {
        let frames = match reader.next()? {
            Some(frames) => frames,
            None => {
                goes_on = false;
                reader.finish()
            }
        };
        for frame in frames {
            if frame.0 <= start {
                before = Some(frame);
                continue;
            }
            for frame in before.take().into_iter().chain([frame]) {
                if !send(Ok(frame)) {
                    return Ok(());
                }
            }
        }
    }
    if let Some(frame) = before {
        send(Ok(frame));
    }
    Ok(())
}

/// How well a film was shown
#[derive(Clone, Copy, Debug, Default)]
pub struct Report {
    pub shown: u32,
    pub left_out: u32,
    /// How far the pictures were from the sound, in seconds: all of them together, and the most
    pub away: f64,
    pub most_away: f64,
}

#[derive(Default)]
struct Wanted {
    path: Option<PathBuf>,
    /// How often another file was opened
    opened: u64,
    area: (i32, i32),
    report: Report,
}

/// The part of the window with the film
pub struct Screen {
    wanted: Arc<Mutex<Wanted>>,
    bell: UnixStream,
}

fn lock(wanted: &Mutex<Wanted>) -> MutexGuard<'_, Wanted> {
    wanted.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Screen {
    /// `complain` hears why a film cannot be shown any more.
    pub fn new(
        inlay: Inlay,
        clock: Arc<Clock>,
        complain: impl Fn(String) + Send + 'static,
    ) -> io::Result<Self> {
        let (bell, ring) = UnixStream::pair()?;
        for end in [&bell, &ring] {
            end.set_nonblocking(true)?;
        }
        clock.set_bell(ring.try_clone()?);
        let device = Device::open()?;
        let wanted = Arc::new(Mutex::new(Wanted::default()));
        let mut show = Show {
            inlay,
            painter: FilmPainter::new(&device)?,
            device,
            clock,
            wanted: Arc::clone(&wanted),
            ring: ring.try_clone()?,
            bell: bell.try_clone()?,
            targets: Vec::new(),
            area: (0, 0),
            opened: 0,
            jumps: 0,
            film: None,
            last: None,
        };
        thread::Builder::new().spawn(move || {
            if let Err(error) = show.run() {
                complain(error.to_string());
            }
        })?;
        Ok(Self { wanted, bell: ring })
    }

    fn change(&self, change: impl FnOnce(&mut Wanted)) {
        change(&mut lock(&self.wanted));
        // If the bell is full, it rings already.
        let _ = (&self.bell).write(&[1]);
    }

    /// Shows another film, or none.
    pub fn open(&self, path: Option<&Path>) {
        self.change(|wanted| {
            wanted.path = path.map(Into::into);
            wanted.opened += 1;
            wanted.report = Report::default();
        });
    }

    /// How many pixels of the window the film gets
    pub fn set_area(&self, area: (i32, i32)) {
        if lock(&self.wanted).area != area {
            self.change(|wanted| wanted.area = area);
        }
    }

    pub fn report(&self) -> Report {
        lock(&self.wanted).report
    }
}

/// Memory for a picture in the size of the window
struct Target {
    buffer: Buffer,
    shown: Shown,
    row: u32,
}

/// A film that is decoded now
struct Playing {
    news: Receiver<News>,
    is_over: Arc<AtomicBool>,
    waiting: VecDeque<(f64, Frame)>,
    /// Its first picture was given to the desktop, or also seen already.
    is_shown: bool,
    has_begun: bool,
    /// Its pictures, as the engine for 3D finds them, by their names
    pictures: HashMap<u16, Buffer>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.is_over.store(true, Ordering::Relaxed);
    }
}

struct Show {
    inlay: Inlay,
    device: Arc<Device>,
    painter: FilmPainter,
    clock: Arc<Clock>,
    wanted: Arc<Mutex<Wanted>>,
    /// Both ends: the thread that decodes rings, too.
    ring: UnixStream,
    bell: UnixStream,
    targets: Vec<Target>,
    area: (i32, i32),
    opened: u64,
    jumps: u64,
    film: Option<Playing>,
    /// What is seen, with where it is for the engine for 3D
    last: Option<(Frame, u64)>,
}

/// Removes the pictures that have a successor from before a moment, and says how many.
fn leave_out<T>(waiting: &mut VecDeque<(f64, T)>, moment: f64) -> u32 {
    let mut left_out = 0;
    while waiting.get(1).is_some_and(|next| next.0 <= moment) {
        waiting.pop_front();
        left_out += 1;
    }
    left_out
}

/// Takes the picture for a moment, and says how many before it come too late.
fn choose<T>(waiting: &mut VecDeque<(f64, T)>, now: f64) -> (Option<(f64, T)>, u32) {
    let left_out = leave_out(waiting, now - EARLY);
    let is_due = waiting.front().is_some_and(|next| next.0 <= now + EARLY);
    (if is_due { waiting.pop_front() } else { None }, left_out)
}

/// The largest area for a film of this size, in the middle
fn fit((width, height): (u32, u32), area: (i32, i32)) -> Rect {
    let (width, height) = (i64::from(width), i64::from(height));
    let (most_wide, most_high) = (i64::from(area.0), i64::from(area.1));
    let (wide, high) = match most_wide * height <= most_high * width {
        true => (most_wide, most_wide * height / width),
        false => (most_high * width / height, most_high),
    };
    let (wide, high) = (wide.max(1) as i32, high.max(1) as i32);
    Rect::new((area.0 - wide) / 2, (area.1 - high) / 2, wide, high)
}

impl Show {
    fn run(&mut self) -> Result<(), Box<dyn Error>> {
        loop {
            let mut bytes = [0; 64];
            while (&self.bell).read(&mut bytes).is_ok_and(|len| len > 0) {}
            let is_new_area = self.follow();
            let now = self.clock.now();
            let can_show = self.inlay.can_show() && self.area.0 > 0 && self.area.1 > 0;
            let mut due = None;
            if let Some(film) = &mut self.film {
                while film.waiting.len() < WAITING
                    && let Ok(news) = film.news.try_recv()
                {
                    film.waiting.push_back(news?);
                }
                if !film.has_begun && film.is_shown && can_show {
                    film.has_begun = true;
                    self.clock.be_ready();
                }
                let left_out = match can_show {
                    true => {
                        let (next, left_out) = choose(&mut film.waiting, now.position);
                        due = next;
                        left_out
                    }
                    false => leave_out(&mut film.waiting, now.position - HIDDEN),
                };
                lock(&self.wanted).report.left_out += left_out;
            }
            if can_show {
                if let Some((time, frame)) = due {
                    self.show(frame)?;
                    let away = (time - self.clock.now().position).abs();
                    let mut wanted = lock(&self.wanted);
                    let report = &mut wanted.report;
                    report.shown += 1;
                    report.away += away;
                    report.most_away = report.most_away.max(away);
                } else if is_new_area && let Some((frame, _)) = self.last.take() {
                    self.show(frame)?;
                }
            }
            let next = self.film.as_ref().and_then(|film| film.waiting.front());
            let timeout = next.filter(|_| now.is_running).map(|(time, _)| {
                let left = match self.inlay.can_show() {
                    true => time - EARLY - self.clock.now().position,
                    false => HIDDEN,
                };
                Duration::from_secs_f64(left.clamp(0.0, 1.0))
            });
            let mut files = [watch(self.bell.as_fd(), false)];
            self.inlay.wait(&mut files, timeout)?;
        }
    }

    /// Does what the window wants. Says whether the last picture has to be drawn again.
    fn follow(&mut self) -> bool {
        let wanted = lock(&self.wanted);
        let (path, opened, area) = (wanted.path.clone(), wanted.opened, wanted.area);
        drop(wanted);
        let now = self.clock.now();
        if opened != self.opened || now.jumps != self.jumps {
            if opened != self.opened {
                self.last = None;
                self.inlay.hide();
            }
            (self.opened, self.jumps) = (opened, now.jumps);
            self.film = path.map(|path| self.start(path, now.position));
        }
        let is_new = area != self.area;
        if is_new {
            self.area = area;
            self.targets.clear();
        }
        is_new
    }

    fn start(&self, path: PathBuf, position: f64) -> Playing {
        let (sender, news) = sync_channel(SENT);
        let is_over = Arc::new(AtomicBool::new(false));
        let mark = Arc::clone(&is_over);
        let ring = self.ring.try_clone();
        thread::spawn(move || {
            let send = |sender: &SyncSender<News>, news| {
                let is_sent = sender.send(news).is_ok();
                if let Ok(mut ring) = ring.as_ref() {
                    let _ = ring.write(&[1]);
                }
                is_sent
            };
            let result = decode(&path, position, &mut |news| send(&sender, news), &mark);
            if let Err(error) = result {
                send(&sender, Err(error.to_string()));
            }
        });
        Playing {
            news,
            is_over,
            waiting: VecDeque::new(),
            is_shown: false,
            has_begun: false,
            pictures: HashMap::new(),
        }
    }

    fn show(&mut self, frame: Frame) -> io::Result<()> {
        let free = |target: &Target| self.inlay.is_free(&target.shown);
        let number = match self.targets.iter().position(free) {
            Some(number) => number,
            // The desktop gives one back soon.
            None if self.targets.len() == TARGETS => return Ok(()),
            None => {
                let target = self.add_target()?;
                self.targets.push(target);
                self.targets.len() - 1
            }
        };
        let surface = &frame.surface;
        let address = match &mut self.film {
            Some(film) => match film.pictures.get(&surface.name) {
                Some(picture) => picture.address,
                None => {
                    let file: OwnedFd = surface.pixels.file()?;
                    let picture = self.device.take(file.as_fd())?;
                    let address = picture.address;
                    film.pictures.insert(surface.name, picture);
                    address
                }
            },
            None => return Ok(()),
        };
        let film = Film {
            address,
            row: surface.row,
            rows: surface.rows,
            start: frame.start,
            size: frame.size,
            colors: Colors {
                matrix: frame.matrix,
                is_full_range: frame.is_full_range,
            },
        };
        let target = &self.targets[number];
        let place = Place {
            address: target.buffer.address,
            row: target.row,
            tiles: Tiles::None,
            is_shared: true,
        };
        let area = fit(frame.seen_size(), self.area);
        self.painter.draw(&film, place, self.area, area)?;
        self.inlay.show(&target.shown);
        if let Some(film) = &mut self.film {
            film.is_shown = true;
        }
        self.last = Some((frame, address));
        Ok(())
    }

    fn add_target(&self) -> io::Result<Target> {
        let row = (self.area.0 as u32 * 4).next_multiple_of(64);
        let len = row as usize * self.area.1 as usize;
        let mut buffer = self.device.buffer_for_screen(len)?;
        // What the film leaves free stays black.
        buffer.words_mut().fill(0);
        let shown = self.inlay.add(buffer.file()?.as_fd(), self.area, row);
        Ok(Target { buffer, shown, row })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_come_in_time() {
        let film = |times: &[f64]| times.iter().map(|time| (*time, ())).collect();
        let mut waiting: VecDeque<_> = film(&[1.0, 1.04, 1.08]);
        assert_eq!(choose(&mut waiting, 0.99), (None, 0));
        assert_eq!(choose(&mut waiting, 0.997), (Some((1.0, ())), 0));
        assert_eq!(choose(&mut waiting, 1.0), (None, 0));
        // One that is a bit late is still shown.
        assert_eq!(choose(&mut waiting, 1.083), (Some((1.04, ())), 0));
        assert_eq!(choose(&mut waiting, 9.0), (Some((1.08, ())), 0));
        assert_eq!(choose(&mut waiting, 9.0), (None, 0));
        let mut waiting = film(&[1.0, 1.04, 1.08, 1.12]);
        assert_eq!(choose(&mut waiting, 1.1), (Some((1.08, ())), 2));
    }

    #[test]
    fn films_keep_their_shape() {
        assert_eq!(fit((1920, 1080), (960, 540)), Rect::new(0, 0, 960, 540));
        assert_eq!(fit((1920, 1080), (960, 600)), Rect::new(0, 30, 960, 540));
        assert_eq!(fit((1080, 1920), (800, 600)), Rect::new(231, 0, 337, 600));
        assert_eq!(fit((4000, 10), (100, 100)), Rect::new(0, 49, 100, 1));
    }
}
