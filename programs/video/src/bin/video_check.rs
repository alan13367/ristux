//! Checks the decoder for films.
//!
//! `video_check FILE...` decodes films, goes to several places of them, and damages them.
//! `video_check --raw FILE` writes all pictures to its output, as FFmpeg does it with
//! `-pix_fmt yuv420p -f rawvideo`.

use std::{
    env,
    error::Error,
    hash::{DefaultHasher, Hasher},
    io::{self, BufWriter, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

use ristux_gpu::Device;
use ristux_video::{Frame, Reader};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The byte at a place in memory with tiles of 128 bytes and 32 rows
fn tiled(row: u32, x: u32, y: u32) -> usize {
    let tile = y / 32 * row * 32 + x / 128 * 4096;
    // Columns of 16 bytes
    (tile + x % 128 / 16 * 512 + y % 32 * 16 + x % 16) as usize
}

/// Y, Cb, and Cr after each other
fn bytes(frame: &Frame) -> Vec<u8> {
    let surface = &frame.surface;
    let words = surface.pixels.words();
    let byte = |x: u32, y: u32| {
        let at = tiled(surface.row, x, y);
        words[at / 4].to_le_bytes()[at % 4]
    };
    let ((left, top), (width, height)) = (frame.start, frame.size);
    let mut bytes = Vec::with_capacity((width * height * 3 / 2) as usize);
    for y in top..top + height {
        bytes.extend((left..left + width).map(|x| byte(x, y)));
    }
    for color in 0..2 {
        for y in 0..height / 2 {
            let y = surface.rows + top / 2 + y;
            let places = (0..width / 2).map(|x| left / 2 * 2 + x * 2 + color);
            bytes.extend(places.map(|x| byte(x, y)));
        }
    }
    bytes
}

fn write_all(path: &Path) -> Result<()> {
    let mut reader = Reader::open(path)?;
    let mut output = BufWriter::new(io::stdout().lock());
    while let Some(frames) = reader.next()? {
        for (_, frame) in frames {
            output.write_all(&bytes(&frame))?;
        }
    }
    for (_, frame) in reader.finish() {
        output.write_all(&bytes(&frame))?;
    }
    Ok(output.flush()?)
}

/// The time of a picture, and a number that depends on all of its pixels
type Seen = (f64, u64);

fn see((time, frame): &(f64, Frame)) -> Seen {
    let mut hasher = DefaultHasher::new();
    hasher.write(&bytes(frame));
    (*time, hasher.finish())
}

/// All pictures from here on, but no more than so many, and how long decoding took
fn read(reader: &mut Reader, most: usize) -> Result<(Vec<Seen>, Duration)> {
    let (mut seen, mut time) = (Vec::new(), Duration::ZERO);
    while seen.len() < most {
        let start = Instant::now();
        let next = reader.next()?;
        time += start.elapsed();
        let Some(frames) = next else {
            seen.extend(reader.finish().iter().map(see));
            break;
        };
        seen.extend(frames.iter().map(see));
    }
    Ok((seen, time))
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

    fn film(&mut self, path: &Path) -> Result<()> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut reader = Reader::open(path)?;
        let (all, time) = read(&mut reader, usize::MAX)?;
        let count = all.len();
        println!("{name}: {count} pictures in {time:?}");
        self.that(&format!("{name} has pictures"), count > 1);
        let is_in_order = all.windows(2).all(|pair| pair[0].0 < pair[1].0);
        self.that(&format!("{name}: the pictures are in order"), is_in_order);

        // From any place on, there are the same pictures as from the start.
        for part in [7, 2, 5, 0, 6, 3] {
            let at = count * part / 8;
            let wanted = all[at];
            reader.seek(wanted.0);
            let mut found = None;
            while found.is_none()
                && let Some(frames) = reader.next()?
            {
                found = frames.iter().map(see).find(|it| it.0 >= wanted.0 - 1e-6);
            }
            let found = found.or(reader
                .finish()
                .iter()
                .map(see)
                .find(|it| it.0 >= wanted.0 - 1e-6));
            self.that(
                &format!("{name}: picture {at} at {:.3} s: {found:?}", wanted.0),
                found.is_some_and(|found| found.1 == wanted.1),
            );
        }

        // Nothing in a damaged film stops the GPU, or changes what comes later.
        let mut random = 0x2545_f491_u32;
        let mut dice = || {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as usize
        };
        for each in [1, 3, 20] {
            reader.seek(0.0);
            let (mut shown, mut number) = (0, 0);
            loop {
                number += 1;
                let result = reader.next_with(|mut bytes| {
                    if number % each == 0 && bytes.len() > 8 {
                        for _ in 0..3 {
                            // Some of them hit what comes before the blocks.
                            let end = [40, bytes.len()][dice() % 2].min(bytes.len());
                            bytes[dice() % end] = dice() as u8;
                        }
                    }
                    bytes
                });
                match result {
                    Ok(Some(frames)) => shown += frames.len(),
                    Ok(None) => break,
                    Err(_) => {}
                }
            }
            println!("{name}: every {each}. part damaged: {shown} pictures");
            self.that(
                &format!("{name}: a bit of damage is no end"),
                each < 20 || shown > 0,
            );
        }
        // The stream may have changed what the decoder knows of the film.
        let (again, _) = read(&mut Reader::open(path)?, usize::MAX)?;
        self.that(&format!("{name}: later films are right"), again == all);
        Ok(())
    }
}

fn run() -> Result<bool> {
    let paths: Vec<_> = env::args_os().skip(1).collect();
    if let [option, path] = paths.as_slice()
        && option == "--raw"
    {
        write_all(Path::new(path))?;
        return Ok(true);
    }
    if let Err(error) = Device::open_for_videos() {
        println!("video_check: there is no GPU: {error}");
        return Ok(true);
    }
    let mut checks = Checks {
        passed: 0,
        failed: 0,
    };
    let other = Reader::open(Path::new("/usr/share/sounds/tone.mp3"));
    checks.that("music is no film", other.is_err());
    for path in &paths {
        let result = checks.film(Path::new(path));
        let name = format!("{}: {result:?}", path.display());
        checks.that(&name, result.is_ok());
    }
    let Checks { passed, failed } = checks;
    println!("video_check: {passed} passed, {failed} failed");
    Ok(failed == 0)
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("video_check: {error}");
            ExitCode::FAILURE
        }
    }
}
