//! `screenshot`: saves a picture of the screen. Only the desktop starts it, when the user presses
//! Print, and gives it the picture. So no program can look at the others.
//!
//! The picture goes into `~/Pictures` and to the clipboard. What is copied belongs to the program
//! that has it, so this one stays, without a window, until something else is copied.

use ristux_language::tr;
use std::{
    env,
    error::Error,
    fs::{self, File},
    io::Read,
    os::fd::FromRawFd,
    path::PathBuf,
};

use ristux_shell::{complain, notices::Notice, status::Time, work};
use ristux_toolkit::{
    drawing::{
        geometry::Rect,
        paint::Picture,
        pictures::to_png,
        shapes,
        text::{Fonts, Style, fade},
    },
    keys,
    settings::Desktop,
    window::{Event, Keys, LEFT_BUTTON, Layer, Place, Pointer, Shape, Window},
};

/// The variable with the number of the open file that has the picture.
const PICTURE: &str = "RISTUX_PICTURE";
/// Whoever pulls less than this has only clicked.
const SMALLEST: i32 = 4;

/// `1280x800`
fn size(text: &str) -> Option<(i32, i32)> {
    let (width, height) = text.split_once('x')?;
    let (width, height) = (width.parse().ok()?, height.parse().ok()?);
    ((1..=16384).contains(&width) && (1..=16384).contains(&height)).then_some((width, height))
}

/// `10,20,300,200`
fn part(text: &str) -> Option<Rect> {
    let mut numbers = text.split(',').map(|number| number.parse().ok());
    let mut next = || numbers.next().flatten();
    Some(Rect::new(next()?, next()?, next()?, next()?))
}

fn read_picture((width, height): (i32, i32)) -> Result<Picture, Box<dyn Error>> {
    let missing = "press Print, Shift+Print for all of the screen, or Alt+Print for one window";
    let number: i32 = env::var(PICTURE).map_err(|_| missing)?.parse()?;
    // SAFETY: the desktop has opened this file for us, and nothing else here uses the number.
    let mut file = unsafe { File::from_raw_fd(number) };
    std::io::Seek::rewind(&mut file)?;
    let mut bytes = vec![0; width as usize * height as usize * 4];
    file.read_exact(&mut bytes)?;
    let pixels = bytes.as_chunks().0.iter().map(|it| u32::from_ne_bytes(*it));
    Ok(Picture {
        width,
        height,
        pixels: pixels.collect(),
        is_opaque: true,
    })
}

/// The area between two places, whichever comes first.
fn between((ax, ay): (i32, i32), (bx, by): (i32, i32)) -> Rect {
    Rect::new(ax.min(bx), ay.min(by), (ax - bx).abs(), (ay - by).abs())
}

/// Shows the picture darker, and what is chosen as it is.
struct Chooser<'a> {
    picture: &'a Picture,
    dark: Vec<u32>,
    fonts: Fonts,
    desktop: Desktop,
    start: Option<(i32, i32)>,
    chosen: Option<Rect>,
}

impl Chooser<'_> {
    fn draw(&mut self, window: &mut Window) {
        let target = window.picture();
        let columns = target.width.min(self.picture.width).max(0) as usize;
        let rows = target.height.min(self.picture.height).max(0);
        let (from, to) = (self.picture.width as usize, target.width as usize);
        let chosen = self
            .chosen
            .and_then(|it| it.intersection(Rect::new(0, 0, columns as i32, rows)));
        for y in 0..rows {
            let (source, start) = (y as usize * from, y as usize * to);
            let line = &mut target.pixels[start..start + columns];
            line.copy_from_slice(&self.dark[source..source + columns]);
            if let Some(it) = chosen.filter(|it| (it.y..it.bottom()).contains(&y)) {
                let bright = it.x as usize..it.right() as usize;
                let picture = &self.picture.pixels[source..source + columns];
                line[bright.clone()].copy_from_slice(&picture[bright]);
            }
        }
        let whole = target.area();
        let accent = 0xff00_0000 | self.desktop.accent;
        let words = match chosen {
            Some(it) => {
                let line = Rect::new(it.x - 1, it.y - 1, it.width + 2, it.height + 2);
                shapes::frame(target, whole, line, 0.0, 1.0, accent);
                format!("{} x {}", it.width, it.height)
            }
            None => tr!("Pull over a part, or press Enter for all. Escape cancels.").into(),
        };
        let size = self.desktop.text_size;
        let line = self.fonts.line(Style::Plain, size, &words);
        let (width, height) = (line.width.ceil() as i32 + 32, (size * 2.4) as i32);
        let place = Rect::new((whole.width - width) / 2, 24, width, height);
        shapes::fill(target, whole, place, 10.0, 0xf01c_1f26);
        let metrics = self.fonts.metrics(Style::Plain, size);
        let top = place.y as f32 + (height as f32 - metrics.above - metrics.below) / 2.0;
        let at = (place.x as f32 + 16.0, top + metrics.above);
        self.fonts.draw(target, whole, &line, at, 0xffff_ffff);
    }
}

/// Lets the user choose a part. Nothing if they do not want any.
fn choose(picture: &Picture, window: &mut Window) -> Result<Option<Rect>, Box<dyn Error>> {
    let half = |pixel: &u32| fade(*pixel, 0x70) | 0xff00_0000;
    let mut chooser = Chooser {
        picture,
        dark: picture.pixels.iter().map(half).collect(),
        fonts: Fonts::default(),
        desktop: Desktop::read(),
        start: None,
        chosen: None,
    };
    window.set_shape(Shape::Crosshair);
    let mut is_new = true;
    loop {
        if is_new && window.can_show() {
            chooser.draw(window);
            let whole = window.picture().area();
            window.show(&[whole])?;
            is_new = false;
        }
        window.wait(&mut [], None)?;
        while let Some(event) = window.next_event() {
            match event {
                Event::Resized => is_new = true,
                Event::Close => return Ok(None),
                Event::Key(key) if key.code == keys::ESCAPE => return Ok(None),
                Event::Key(key) if [keys::ENTER, keys::KEYPAD_ENTER].contains(&key.code) => {
                    return Ok(Some(picture.area()));
                }
                Event::Pointer(what, (x, y), _) => {
                    let place = (x as i32, y as i32);
                    match what {
                        Pointer::Press(LEFT_BUTTON, _) => chooser.start = Some(place),
                        Pointer::Press(..) => return Ok(None),
                        Pointer::Release(LEFT_BUTTON) => {
                            chooser.start = None;
                            let is_large = |it: &Rect| it.width.min(it.height) >= SMALLEST;
                            if let Some(chosen) = chooser.chosen.take().filter(is_large) {
                                return Ok(Some(chosen));
                            }
                        }
                        _ => chooser.chosen = chooser.start.map(|start| between(start, place)),
                    }
                    is_new |= chooser.start.is_some();
                }
                _ => {}
            }
        }
    }
}

/// `~/Pictures/Screenshot 2026-12-26 18.30.05.png`, or with a number behind it.
fn free_path() -> Result<PathBuf, Box<dyn Error>> {
    let home = env::var_os("HOME").ok_or(tr!("there is no home directory"))?;
    let directory = PathBuf::from(home).join("Pictures");
    fs::create_dir_all(&directory)?;
    let time = Time::now();
    let name = format!(
        "Screenshot {}-{:02}-{:02} {:02}.{:02}.{:02}.png",
        time.year,
        time.month + 1,
        time.day,
        time.hour,
        time.minute,
        time.second
    );
    Ok(work::free_name(&directory, name.as_ref()))
}

fn run() -> Result<(), Box<dyn Error>> {
    let words: Vec<String> = env::args().skip(1).collect();
    let size = words.first().and_then(|word| size(word));
    let picture = read_picture(size.unwrap_or((1, 1)))?;
    let known = words
        .get(1)
        .map(|word| part(word).ok_or(tr!("this is no area")));
    let known = known.transpose()?;
    let place = match known {
        // Something has to be there for the clipboard.
        Some(_) => Place {
            layer: Layer::Overlay,
            size: (1, 1),
            sides: [true, false, false, true],
            margin: [0; 4],
            room: -1,
            keys: Keys::Never,
        },
        None => Place {
            layer: Layer::Overlay,
            size: (0, 0),
            sides: [true; 4],
            margin: [0; 4],
            room: -1,
            keys: Keys::Always,
        },
    };
    let mut window = Window::new_panel("screenshot", &place)?;
    let part = match known {
        Some(part) => Some(part),
        None => choose(&picture, &mut window)?,
    };
    window.hide();
    let Some(part) = part else {
        return Ok(());
    };
    let png = to_png(&picture, part)?;
    drop(picture);
    let path = free_path()?;
    fs::write(&path, &png)?;
    window.copy_png(png);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let notice = Notice {
        title: tr!("Picture of the screen").into(),
        body: tr!("{} is in Pictures, and can be pasted", name),
        icon: "image".into(),
        ..Notice::default()
    };
    let _ = notice.send();
    loop {
        window.wait(&mut [], None)?;
        while let Some(event) = window.next_event() {
            if matches!(event, Event::Replaced | Event::Close) {
                return Ok(());
            }
        }
    }
}

fn main() {
    match run() {
        Err(error) if !ristux_toolkit::window::is_end(&*error) => {
            complain("screenshot", &error);
            let notice = Notice {
                title: tr!("There is no picture of the screen").into(),
                body: error.to_string(),
                icon: "triangle-alert".into(),
                ..Notice::default()
            };
            let _ = notice.send();
            std::process::exit(1);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_checked() {
        assert_eq!(size("1280x800"), Some((1280, 800)));
        for bad in ["", "0x5", "5", "-1x3", "99999x2"] {
            assert_eq!(size(bad), None, "{bad}");
        }
        assert_eq!(part("1,2,3,4"), Some(Rect::new(1, 2, 3, 4)));
        assert_eq!(part("1,2,3"), None);
    }

    #[test]
    fn parts_can_be_pulled_in_all_directions() {
        for (one, two) in [((2, 3), (12, 8)), ((12, 8), (2, 3)), ((2, 8), (12, 3))] {
            assert_eq!(between(one, two), Rect::new(2, 3, 10, 5));
        }
    }

    #[test]
    fn parts_become_files() {
        let mut picture = Picture::new(4, 3);
        picture.pixels[4 + 2] = 0xff12_3456;
        let png = to_png(&picture, Rect::new(2, 1, 9, 9)).unwrap();
        let path = env::temp_dir().join(format!("shot-{}.png", std::process::id()));
        fs::write(&path, png).unwrap();
        let read = ristux_toolkit::drawing::pictures::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!((read.width, read.height), (2, 2));
        assert_eq!(read.pixels[0], 0xff12_3456);
        assert!(to_png(&picture, Rect::new(9, 9, 2, 2)).is_err());
    }
}
