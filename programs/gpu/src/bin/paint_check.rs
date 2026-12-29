//! Checks that the GPU draws the same as the processor, and measures both.
//!
//! `paint_check` compares pictures. `paint_check speed` draws what a desktop with 3840x2160 pixels
//! has to draw.

use std::{
    env,
    error::Error,
    hint,
    process::ExitCode,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use ristux_drawing::{
    geometry::{Point, Rect, Region},
    paint::{Canvas, Content, CpuPainter, Item, Painter, Picture},
    pixels::{Foreign, Pixels, Place, Tiles},
};
use ristux_gpu::{Buffer, Colors, Device, Film, FilmPainter, GpuPainter};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Numbers that look random, and are the same each time.
struct Dice(u32);

impl Dice {
    fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    fn below(&mut self, end: i32) -> i32 {
        (self.next() % end as u32) as i32
    }

    /// A color with an opacity, already multiplied with it.
    fn color(&mut self, is_opaque: bool) -> u32 {
        let opacity = if is_opaque { 255 } else { self.next() % 256 };
        let mut channel = || self.next() % (opacity + 1);
        opacity << 24 | channel() << 16 | channel() << 8 | channel()
    }

    fn picture(&mut self, width: i32, height: i32, is_opaque: bool) -> Rc<Picture> {
        let mut picture = Picture::new(width, height);
        picture.is_opaque = is_opaque;
        picture.pixels.iter_mut().for_each(|pixel| {
            *pixel = self.color(is_opaque);
            if is_opaque {
                // Programs can leave anything where the opacity would be.
                *pixel ^= self.next() << 24;
            }
        });
        Rc::new(picture)
    }

    fn area(&mut self, size: i32) -> Rect {
        let (x, y) = (self.below(size + 40) - 20, self.below(size + 40) - 20);
        Rect::new(x, y, 1 + self.below(size), 1 + self.below(size))
    }
}

struct Checks {
    passed: u32,
    failed: u32,
}

impl Checks {
    fn that(&mut self, name: &str, is_right: bool) {
        if is_right {
            self.passed += 1;
        } else {
            self.failed += 1;
            println!("FAILED: {name}");
        }
    }

    /// Lets both draw over the same, and compares each part of each color.
    fn same(
        &mut self,
        name: &str,
        painter: &mut GpuPainter,
        (width, height): (i32, i32),
        items: &[Item],
        damage: &Region,
    ) {
        let mut below = Picture::new(width, height);
        let mut number = 0;
        below.pixels.iter_mut().for_each(|pixel| {
            number += 1;
            *pixel = 0xff00_0000 | number * 77 & 0xff_ffff;
        });
        let mut ours = below.clone();
        painter.paint(&mut ours.canvas(), items, damage);
        CpuPainter.paint(&mut below.canvas(), items, damage);
        let pixels = || ours.pixels.iter().zip(&below.pixels);
        let wrong = pixels().filter(|(a, b)| distance(**a, **b) > 1).count();
        let inexact = pixels().filter(|(a, b)| distance(**a, **b) > 0).count();
        if wrong > 0 {
            let at = pixels().position(|(a, b)| distance(*a, *b) > 1);
            let at = at.unwrap_or(0);
            println!(
                "{name}: {wrong} pixels are wrong, such as {},{}: {:08x} instead of {:08x}",
                at as i32 % width,
                at as i32 / width,
                ours.pixels[at],
                below.pixels[at],
            );
        } else if env::args().any(|word| word == "verbose") {
            println!(
                "{name}: {inexact} of {} differ in the last bit",
                below.pixels.len()
            );
        }
        // Otherwise the processor would have drawn both.
        let is_by_gpu = ours.canvas().place.is_some() && !painter.is_broken();
        self.that(name, wrong == 0 && is_by_gpu);
    }
}

/// How different two colors are. The screen has no use for the fourth byte.
fn distance(a: u32, b: u32) -> u8 {
    let pairs = a.to_le_bytes().into_iter().zip(b.to_le_bytes()).take(3);
    pairs.map(|(a, b)| a.abs_diff(b)).max().unwrap_or(0)
}

fn region(areas: &[Rect]) -> Region {
    let mut region = Region::default();
    areas.iter().for_each(|area| region.add(*area));
    region
}

fn check_each(checks: &mut Checks, painter: &mut GpuPainter) {
    let mut dice = Dice(1);
    let size = (200, 150);
    let whole = region(&[Rect::new(0, 0, size.0, size.1)]);
    let area = Rect::new(20, 10, 100, 90);
    let color = |color| Item::new(area, Content::Color(color));
    for (name, item) in [
        ("a color", color(0xff12_3456)),
        ("a color that mixes", color(0x8040_2010)),
        ("a color brighter than its opacity", color(0x10ff_ffff)),
        ("a color that nobody sees", color(0)),
    ] {
        checks.same(name, painter, size, &[item], &whole);
    }
    for (is_opaque, kind) in [(true, "opaque"), (false, "clear")] {
        for (width, height) in [(1, 1), (7, 5), (100, 90), (133, 61), (400, 300)] {
            let picture = dice.picture(width, height, is_opaque);
            let name = format!("a picture of {width}x{height}, {kind}");
            let item = Item::picture(&picture, Point::new(13, 9));
            checks.same(&name, painter, size, &[item], &whole);
            let part = Content::Picture(Rc::clone(&picture), Point::new(width / 3, height / 4));
            let item = Item::new(area, part);
            checks.same(&format!("a part of {name}"), painter, size, &[item], &whole);
            let mut item = Item::picture(&picture, Point::new(5, 3));
            if width > 50 {
                item.rounded = Some((item.area, 12));
                let name = format!("{name}, with round corners");
                checks.same(&name, painter, size, &[item], &whole);
            }
        }
    }
    // Large ones can start a few rows later for the GPU. Their rows are multiples of 64 bytes.
    for is_opaque in [true, false] {
        let picture = dice.picture(128, 120, is_opaque);
        for y in [-3, -2, -1, 0, 1, 2, 3, 34] {
            let mut item = Item::picture(&picture, Point::new(11, y));
            item.rounded = Some((item.area, 12));
            let name = format!("a picture from row {y} on, opaque: {is_opaque}");
            let thin = region(&[Rect::new(0, y.max(0) + 1, size.0, 1)]);
            checks.same(&name, painter, size, &[item], &whole);
            let part = Content::Picture(Rc::clone(&picture), Point::new(5, 7));
            let item = Item::new(Rect::new(11, y, 100, 90), part);
            checks.same(&format!("a part of {name}"), painter, size, &[item], &whole);
            let item = Item::picture(&picture, Point::new(11, y));
            checks.same(&format!("a row of {name}"), painter, size, &[item], &thin);
        }
    }
    for (width, height) in [(3, 3), (30, 20), (31, 41), (150, 100)] {
        let picture = dice.picture(width, height, false);
        for area in [area, Rect::new(-5, 60, 190, 7), Rect::new(3, 3, 2, 140)] {
            let item = Item::new(area, Content::Stretched(Rc::clone(&picture)));
            let name = format!("{width}x{height} as {}x{}", area.width, area.height);
            checks.same(&name, painter, size, &[item], &whole);
        }
    }
    checks.same("nothing at all", painter, size, &[], &whole);
}

fn check_scenes(checks: &mut Checks, painter: &mut GpuPainter) {
    let mut dice = Dice(7);
    for round in 0..40 {
        let size = (301 + round * 13, 200 + round * 7);
        let mut items = vec![Item::picture(
            &dice.picture(size.0, size.1, true),
            Point::default(),
        )];
        for _ in 0..12 {
            let area = dice.area(size.1);
            let is_opaque = dice.below(2) == 0;
            let content = match dice.below(4) {
                0 => Content::Color(dice.color(is_opaque)),
                1 => Content::Stretched(dice.picture(9, 11, false)),
                _ => {
                    let picture = dice.picture(area.width, area.height, is_opaque);
                    Content::Picture(picture, Point::default())
                }
            };
            let mut item = Item::new(area, content);
            if area.width > 40 && area.height > 40 && matches!(item.content, Content::Picture(..)) {
                item.rounded = Some((area, 4 + dice.below(12)));
            }
            items.push(item);
        }
        let damage: Vec<Rect> = (0..1 + round % 5).map(|_| dice.area(size.1)).collect();
        checks.same(
            &format!("scene {round}"),
            painter,
            size,
            &items,
            &region(&damage),
        );
    }
    // More than fits into one run
    let mut items = Vec::new();
    for index in 0..9000 {
        let area = Rect::new(index % 300, index / 30, 5, 5);
        items.push(Item::new(area, Content::Color(dice.color(false))));
    }
    let whole = region(&[Rect::new(0, 0, 310, 310)]);
    checks.same("thousands of colors", painter, (310, 310), &items, &whole);
    let mut items = Vec::new();
    for index in 0..700 {
        let picture = dice.picture(40, 30, false);
        items.push(Item::picture(&picture, Point::new(index % 270, index / 3)));
    }
    checks.same("hundreds of pictures", painter, (310, 310), &items, &whole);
}

/// A buffer of another program
struct Lent {
    buffer: Buffer,
    row: u32,
    tiles: Tiles,
}

impl Foreign for Lent {
    fn place(&self) -> Place {
        Place {
            address: self.buffer.address,
            row: self.row,
            tiles: self.tiles,
            is_shared: true,
        }
    }
}

/// Where a byte is in a picture whose memory consists of tiles of 4 KiB.
fn tiled(tiles: Tiles, row: usize, x: usize, y: usize) -> usize {
    match tiles {
        Tiles::None => y * row + x,
        Tiles::X => y / 8 * 8 * row + x / 512 * 4096 + y % 8 * 512 + x % 512,
        Tiles::Y => {
            let columns = x % 128 / 16 * 512;
            y / 32 * 32 * row + x / 128 * 4096 + columns + y % 32 * 16 + x % 16
        }
    }
}

fn check_others(checks: &mut Checks, painter: &mut GpuPainter, device: &Arc<Device>) -> Result<()> {
    let other = Device::open()?;
    let mut dice = Dice(3);
    let (width, height) = (300, 200);
    let picture = dice.picture(width, height, true);
    let size = (320, 240);
    let whole = region(&[Rect::new(0, 0, size.0, size.1)]);
    let item = |picture: &Rc<Picture>| Item::picture(picture, Point::new(9, 5));
    let mut expected = Picture::new(size.0, size.1);
    CpuPainter.paint(&mut expected.canvas(), &[item(&picture)], &whole);
    for tiles in [Tiles::None, Tiles::X, Tiles::Y] {
        let row = 1536;
        let mut lent = other.buffer(row * 224)?;
        let words = lent.words_mut();
        for (at, pixel) in picture.pixels.iter().enumerate() {
            let (x, y) = (at % width as usize * 4, at / width as usize);
            words[tiled(tiles, row, x, y) / 4] = *pixel;
        }
        let foreign = Lent {
            buffer: device.take(std::os::fd::AsFd::as_fd(&lent.file()?))?,
            row: row as u32,
            tiles,
        };
        let foreign = Rc::new(Picture {
            width,
            height,
            pixels: Pixels::foreign(Arc::new(foreign)),
            is_opaque: true,
        });
        let mut drawn = Picture::new(size.0, size.1);
        painter.paint(&mut drawn.canvas(), &[item(&foreign)], &whole);
        let name = format!("a picture of another program, tiles {tiles:?}");
        let mut pixels = drawn.pixels.iter().zip(expected.pixels.iter());
        let is_same = pixels.all(|(a, b)| distance(*a, *b) == 0);
        checks.that(&name, is_same && !painter.is_broken());
    }
    // As the desktop draws for the screen
    let (row, picture) = (1536, dice.picture(size.0, size.1, false));
    let items = [
        item(&picture),
        Item::new(Rect::new(3, 70, 99, 99), Content::Color(0x7010_2030)),
    ];
    for tiles in [Tiles::None, Tiles::X] {
        let mut screen = device.buffer_for_screen(row * 240)?;
        screen.words_mut().fill(0xff00_ff00);
        let mut expected = Picture::new(size.0, size.1);
        expected.pixels.fill(0xff00_ff00);
        CpuPainter.paint(&mut expected.canvas(), &items, &whole);
        let place = Place {
            address: screen.address,
            row: row as u32,
            tiles,
            is_shared: true,
        };
        let mut canvas = Canvas {
            width: size.0,
            height: size.1,
            row: row / 4,
            place: Some(place),
            pixels: screen.words_mut(),
        };
        painter.paint(&mut canvas, &items, &whole);
        let is_same = expected.pixels.iter().enumerate().all(|(at, pixel)| {
            let (x, y) = (at % size.0 as usize * 4, at / size.0 as usize);
            distance(screen.words()[tiled(tiles, row, x, y) / 4], *pixel) <= 1
        });
        let name = format!("a picture for the screen, tiles {tiles:?}");
        checks.that(&name, is_same && !painter.is_broken());
    }
    let null = std::fs::File::open("/dev/null")?;
    let taken = device.take(std::os::fd::AsFd::as_fd(&null));
    checks.that("something else is no buffer", taken.is_err());
    Ok(())
}

/// The processor goes on when the GPU cannot.
/// Draws parts of films in other sizes, and compares them with what the processor calculates.
fn check_films(checks: &mut Checks, device: &Arc<Device>) -> Result<()> {
    const ROW: u32 = 128;
    const ROWS: u32 = 64;
    let mut dice = Dice(0x51f1_5e5d);
    let mut memory = device.buffer((ROW * (ROWS + ROWS / 2)) as usize)?;
    memory.words_mut().iter_mut().for_each(|word| {
        // Neighbors are not too different, as in films, or a little step makes a large difference.
        let base = dice.next() & 0x3f3f_3f3f;
        *word = base + 0x5050_5050;
    });
    let bytes: Vec<u8> = memory
        .words()
        .iter()
        .flat_map(|it| it.to_le_bytes())
        .collect();
    let byte = |x: i32, y: i32| f32::from(bytes[tiled(Tiles::Y, ROW as usize, x as usize, y as usize)]);
    let mut painter = FilmPainter::new(device)?;
    let size = (100, 90);
    let row = 448;
    let areas = [
        Rect::new(3, 5, 70, 50),
        Rect::new(0, 0, 100, 90),
        Rect::new(10, 60, 40, 30),
        Rect::new(99, 1, 1, 80),
    ];
    for (index, area) in areas.into_iter().enumerate() {
        for (matrix, is_full_range) in [(1, false), (6, true), (9, false)] {
            let film = Film {
                address: memory.address,
                row: ROW,
                rows: ROWS,
                start: (0, 0),
                size: (70, 50),
                colors: Colors {
                    matrix,
                    is_full_range,
                },
            };
            let mut target = device.buffer_for_screen(row * size.1 as usize)?;
            target.words_mut().fill(0x1234_5678);
            let place = Place {
                address: target.address,
                row: row as u32,
                tiles: Tiles::None,
                is_shared: true,
            };
            painter.draw(&film, place, size, area)?;
            // Between four pixels, of which none is beyond the edges
            let read = |x: f32, y: f32, limit: (i32, i32), at: &dyn Fn(i32, i32) -> f32| {
                let (x, y) = (x - 0.5, y - 0.5);
                let part = |value: f32, right: f32| [1.0 - (value - right), value - right];
                let (across, down) = (part(x, x.floor()), part(y, y.floor()));
                let mut sum = 0.0;
                for (dy, down) in down.into_iter().enumerate() {
                    for (dx, across) in across.into_iter().enumerate() {
                        let x = (x.floor() as i32 + dx as i32).clamp(0, limit.0 - 1);
                        let y = (y.floor() as i32 + dy as i32).clamp(0, limit.1 - 1);
                        sum += at(x, y) * across * down;
                    }
                }
                sum / 255.0
            };
            let factors = film.colors.factors();
            let mut most = 0;
            let mut is_kept = true;
            for (at, pixel) in target.words().iter().enumerate() {
                let (x, y) = ((at % (row / 4)) as i32, (at / (row / 4)) as i32);
                if y >= size.1 || x >= size.0 {
                    continue;
                }
                if !area.contains(Point::new(x, y)) {
                    is_kept &= *pixel == 0x1234_5678;
                    continue;
                }
                let place = |at: i32, start: i32, len: i32, whole: i32| {
                    ((at - start) as f32 + 0.5) * whole as f32 / len as f32
                };
                let x = place(x, area.x, area.width, 70);
                let y = place(y, area.y, area.height, 50);
                let bright = read(x, y, (70, 50), &byte);
                let color = |number: i32| {
                    let at = |x: i32, y: i32| byte(x * 2 + number, ROWS as i32 + y);
                    read(x / 2.0 + 0.25, y / 2.0, (35, 25), &at)
                };
                let film = [bright, color(0), color(1)];
                let rgb = factors.map(|[a, b, c, more]| {
                    let sum = a * film[0] + b * film[1] + c * film[2] + more;
                    (sum.clamp(0.0, 1.0) * 255.0).round() as u32
                });
                let right = rgb[0] << 16 | rgb[1] << 8 | rgb[2];
                most = most.max(distance(*pixel & 0xff_ffff, right));
            }
            checks.that(&format!("film {index} {matrix}: {most} away"), most <= 2);
            checks.that(&format!("around film {index} {matrix}"), is_kept);
        }
    }
    Ok(())
}

fn check_end(checks: &mut Checks, painter: &mut GpuPainter, device: &Device) {
    let nowhere = 0x1000;
    let result = device.run(nowhere, Duration::from_secs(10));
    checks.that("commands that are not there", result.is_err());
    let mut picture = Picture::new(200, 100);
    let item = Item::new(Rect::new(10, 10, 50, 50), Content::Color(0xff11_2233));
    let whole = region(&[picture.area()]);
    let items = [item];
    checks.same("the first error", painter, (200, 100), &items, &whole);
    let [item] = items;
    // It has started again just now, so one more error is enough.
    painter.hang_after(0, 1);
    painter.paint(&mut picture.canvas(), &[item], &whole);
    checks.that("the painter has seen it", painter.is_broken());
    checks.that(
        "the processor has drawn instead",
        picture.pixels[20 * 200 + 20] == 0xff11_2233 && picture.pixels[0] == 0,
    );
    checks.that(
        "new pictures do without the GPU",
        Picture::new(500, 500).pixels.place(500).is_none(),
    );
}

/// How long it takes, and how long the processor is busy.
fn time(mut action: impl FnMut()) -> (f64, f64) {
    let busy = || {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: this writes the time there.
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &raw mut now) };
        now.tv_sec as f64 * 1e3 + now.tv_nsec as f64 / 1e6
    };
    action();
    let (mut times, first) = (Vec::new(), busy());
    let start = Instant::now();
    while times.len() < 5 || start.elapsed() < Duration::from_millis(700) {
        let start = Instant::now();
        action();
        times.push(start.elapsed().as_secs_f64() * 1e3);
    }
    let busy = (busy() - first) / times.len() as f64;
    times.sort_by(f64::total_cmp);
    (times[times.len() / 2], busy)
}

fn measure(painter: &mut GpuPainter, device: &Arc<Device>) -> Result<()> {
    let (width, height) = (3840, 2160);
    let mut dice = Dice(5);
    let row = width as usize * 4;
    let mut screen = device.buffer_for_screen(row * 2176)?;
    let mut memory = Picture::new(width, height);
    let background = dice.picture(width, height, true);
    let window = dice.picture(2400, 1500, true);
    let clear = dice.picture(2400, 1500, false);
    let shadow = dice.picture(61, 61, false);
    let whole = Rect::new(0, 0, width, height);
    let show = |picture: &Rc<Picture>, x, y| Item::picture(picture, Point::new(x, y));
    let windows = |count: i32| {
        let mut items = vec![show(&background, 0, 0)];
        for index in 0..count {
            let mut item = show(&window, 100 + index * 90, 60 + index * 70);
            let area = item.area;
            let around = Rect::new(area.x - 30, area.y - 30, area.width + 60, area.height + 60);
            items.push(Item::new(around, Content::Stretched(Rc::clone(&shadow))));
            item.rounded = Some((area, 20));
            items.push(item);
        }
        items
    };
    let scenes = [
        (
            "one color",
            vec![Item::new(whole, Content::Color(0xff20_4060))],
            whole,
        ),
        ("the background", vec![show(&background, 0, 0)], whole),
        (
            "the same, 2 rows further down",
            vec![show(&background, 0, 2)],
            whole,
        ),
        ("six windows with shadows", windows(6), whole),
        (
            "a window that one can see through",
            vec![show(&background, 0, 0), show(&clear, 300, 200)],
            whole,
        ),
        (
            "a line of text in a window",
            windows(3),
            Rect::new(600, 700, 900, 30),
        ),
    ];
    println!("At {width}x{height}, in ms    processor      GPU, with the processor busy");
    for (name, items, damage) in &scenes {
        let damage = region(&[*damage]);
        let (by_cpu, _) = time(|| CpuPainter.paint(&mut memory.canvas(), items, &damage));
        let place = Place {
            address: screen.address,
            row: row as u32,
            tiles: Tiles::X,
            is_shared: true,
        };
        let (by_gpu, busy) = time(|| {
            let mut canvas = Canvas {
                width,
                height,
                row: row / 4,
                place: Some(place),
                pixels: screen.words_mut(),
            };
            painter.paint(&mut canvas, items, &damage);
        });
        println!("{name:34} {by_cpu:8.3} {by_gpu:8.3} {busy:8.3}");
    }
    hint::black_box(&memory);
    if painter.is_broken() {
        return Err("the GPU has failed".into());
    }
    Ok(())
}

fn run() -> Result<bool> {
    let device = match Device::open() {
        Ok(device) => device,
        Err(error) => {
            println!("paint_check: there is no GPU: {error}");
            return Ok(true);
        }
    };
    let mut painter = GpuPainter::new(&device)?;
    let mut checks = Checks {
        passed: 0,
        failed: 0,
    };
    if env::args().any(|word| word == "speed") {
        painter.share_pictures();
        measure(&mut painter, &device)?;
        return Ok(true);
    }
    // Only pictures that the GPU finds can be drawn into.
    painter.share_pictures();
    check_each(&mut checks, &mut painter);
    check_scenes(&mut checks, &mut painter);
    check_others(&mut checks, &mut painter, &device)?;
    check_films(&mut checks, &device)?;
    check_end(&mut checks, &mut painter, &device);
    println!(
        "paint_check: {} passed, {} failed",
        checks.passed, checks.failed
    );
    Ok(checks.failed == 0)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("paint_check: {error}");
            ExitCode::FAILURE
        }
    }
}
