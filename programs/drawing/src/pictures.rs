//! Pictures from files, and in other sizes.

use std::{
    fs::File,
    io::{BufRead, BufReader, Cursor, Seek},
    path::Path,
};

use zune_jpeg::{
    JpegDecoder,
    zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions},
};

use crate::{
    geometry::Rect,
    paint::{Picture, over},
};

/// More would only fill the memory.
const MOST_PIXELS: u64 = 100_000_000;

type Error = Box<dyn std::error::Error>;

/// Reads a PNG or JPEG file, whatever its name is.
pub fn read(path: &Path) -> Result<Picture, Error> {
    let mut start = [0; 3];
    let is_read = std::io::Read::read_exact(&mut File::open(path)?, &mut start);
    is_read.map_err(|_| "this is not a picture")?;
    match start {
        // Large ones are read piece by piece.
        [0x89, b'P', b'N'] => read_png(BufReader::new(File::open(path)?)),
        _ => from_bytes(&std::fs::read(path)?),
    }
}

/// The same for a file that is in memory, such as the cover of an album.
pub fn from_bytes(bytes: &[u8]) -> Result<Picture, Error> {
    match bytes {
        [0x89, b'P', b'N', ..] => read_png(Cursor::new(bytes)),
        [0xff, 0xd8, 0xff, ..] => read_jpeg(bytes),
        _ => Err("this is neither PNG nor JPEG".into()),
    }
}

/// The part of a picture as the contents of a PNG file, without its opacity.
pub fn to_png(picture: &Picture, part: Rect) -> Result<Vec<u8>, Error> {
    let part = part.intersection(picture.area());
    let part = part.ok_or("this is outside of the picture")?;
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, part.width as u32, part.height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut colors = Vec::with_capacity(part.width as usize * part.height as usize * 3);
    for y in part.y..part.bottom() {
        let start = y as usize * picture.width as usize + part.x as usize;
        let row = &picture.pixels[start..start + part.width as usize];
        colors.extend(row.iter().flat_map(|pixel| {
            let [_, red, green, blue] = pixel.to_be_bytes();
            [red, green, blue]
        }));
    }
    writer.write_image_data(&colors)?;
    writer.finish()?;
    Ok(bytes)
}

fn check(width: u32, height: u32) -> Result<(), Error> {
    match u64::from(width) * u64::from(height) {
        0 => Err("the picture is empty".into()),
        ..=MOST_PIXELS => Ok(()),
        _ => Err("the picture is too large".into()),
    }
}

/// Puts red, green, and blue together, and multiplies them with their opacity.
fn pixel(red: u8, green: u8, blue: u8, opacity: u8) -> u32 {
    let color = u32::from_be_bytes([0xff, red, green, blue]);
    match opacity {
        0xff => color,
        opacity => crate::text::fade(color, opacity),
    }
}

fn read_png(input: impl BufRead + Seek) -> Result<Picture, Error> {
    let mut decoder = png::Decoder::new(input);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let (width, height) = (reader.info().width, reader.info().height);
    check(width, height)?;
    let len = reader
        .output_buffer_size()
        .ok_or("the picture is too large")?;
    let mut bytes = vec![0; len];
    let frame = reader.next_frame(&mut bytes)?;
    let bytes = &bytes[..frame.buffer_size()];
    let pixels: Vec<u32> = match frame.color_type {
        png::ColorType::Grayscale => bytes.iter().map(|it| pixel(*it, *it, *it, 255)).collect(),
        png::ColorType::GrayscaleAlpha => {
            let pixels = bytes.as_chunks::<2>().0.iter();
            pixels
                .map(|[it, opacity]| pixel(*it, *it, *it, *opacity))
                .collect()
        }
        png::ColorType::Rgb => {
            let pixels = bytes.as_chunks::<3>().0.iter();
            pixels.map(|[r, g, b]| pixel(*r, *g, *b, 255)).collect()
        }
        png::ColorType::Rgba => {
            let pixels = bytes.as_chunks::<4>().0.iter();
            pixels.map(|[r, g, b, a]| pixel(*r, *g, *b, *a)).collect()
        }
        png::ColorType::Indexed => return Err("the colors are missing".into()),
    };
    finish(width, height, pixels)
}

fn read_jpeg(bytes: &[u8]) -> Result<Picture, Error> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers()?;
    let (width, height) = decoder.dimensions().ok_or("the picture has no size")?;
    let (width, height) = (width as u32, height as u32);
    check(width, height)?;
    let bytes = decoder.decode()?;
    let pixels = bytes.as_chunks::<3>().0.iter();
    let pixels = pixels.map(|[r, g, b]| pixel(*r, *g, *b, 255)).collect();
    finish(width, height, pixels)
}

fn finish(width: u32, height: u32, pixels: Vec<u32>) -> Result<Picture, Error> {
    if pixels.len() as u64 != u64::from(width) * u64::from(height) {
        return Err("a part of the picture is missing".into());
    }
    Ok(Picture {
        width: width as i32,
        height: height as i32,
        is_opaque: pixels.iter().all(|pixel| pixel >> 24 == 0xff),
        pixels: pixels.into(),
    })
}

/// The same in another size.
pub fn scaled(picture: &Picture, width: i32, height: i32) -> Picture {
    let whole = (0.0, 0.0, picture.width as f32, picture.height as f32);
    part(picture, whole, width, height)
}

/// Fills an area without changing the shapes in the picture, so two of its sides may be cut off.
pub fn covering(picture: &Picture, width: i32, height: i32) -> Picture {
    let (own_width, own_height) = (picture.width as f32, picture.height as f32);
    let scale = (own_width / width.max(1) as f32).min(own_height / height.max(1) as f32);
    let seen = (width as f32 * scale, height as f32 * scale);
    let left = (own_width - seen.0) / 2.0;
    let top = (own_height - seen.1) / 2.0;
    part(picture, (left, top, seen.0, seen.1), width, height)
}

/// The pixels of one axis that one new pixel comes from, with how much each of them counts.
fn sources(start: f32, len: f32, count: i32, limit: i32) -> Vec<Vec<(usize, f32)>> {
    let step = len / count.max(1) as f32;
    // Every pixel reaches at least to the next ones, so that larger pictures are smooth.
    let reach = step.max(1.0);
    let place = |number: i32| start + (number as f32 + 0.5) * step;
    let weights = (0..count).map(|number| {
        let middle = place(number);
        let first = (middle - reach - 0.5).floor() as i32;
        let last = (middle + reach + 0.5).ceil() as i32;
        let mut found: Vec<(usize, f32)> = Vec::new();
        let mut sum = 0.0;
        for source in first..=last {
            let weight = 1.0 - ((source as f32 + 0.5 - middle) / reach).abs();
            if weight > 0.0 {
                sum += weight;
                let source = source.clamp(0, limit - 1) as usize;
                match found.last_mut().filter(|(last, _)| *last == source) {
                    Some((_, before)) => *before += weight,
                    None => found.push((source, weight)),
                }
            }
        }
        found.iter_mut().for_each(|(_, weight)| *weight /= sum);
        found
    });
    weights.collect()
}

fn part(
    picture: &Picture,
    (left, top, seen_width, seen_height): (f32, f32, f32, f32),
    width: i32,
    height: i32,
) -> Picture {
    let mut result = Picture::new(width, height);
    result.is_opaque = picture.is_opaque;
    if result.pixels.is_empty() || picture.pixels.is_empty() {
        return result;
    }
    let columns = sources(left, seen_width, width, picture.width);
    let rows = sources(top, seen_height, height, picture.height);
    let split = |pixel: u32| pixel.to_le_bytes().map(f32::from);
    // Rows that are narrower already, as long as another one needs them.
    let mut narrow: Vec<(usize, Vec<[f32; 4]>)> = Vec::new();
    let lines = result.pixels.chunks_mut(width as usize);
    for (line, row) in lines.zip(&rows) {
        let first = row.first().map_or(0, |(source, _)| *source);
        narrow.retain(|(number, _)| *number >= first);
        let mut sums = vec![[0.0f32; 4]; width as usize];
        for (number, weight) in row {
            if !narrow.iter().any(|(known, _)| known == number) {
                let start = number * picture.width as usize;
                let source = &picture.pixels[start..start + picture.width as usize];
                let pixels = columns.iter().map(|column| {
                    column.iter().fold([0.0; 4], |mut sum, (place, weight)| {
                        let values = split(source[*place]);
                        sum.iter_mut()
                            .zip(values)
                            .for_each(|(sum, value)| *sum += value * weight);
                        sum
                    })
                });
                narrow.push((*number, pixels.collect()));
            }
            let Some((_, pixels)) = narrow.iter().find(|(known, _)| known == number) else {
                continue;
            };
            for (sum, pixel) in sums.iter_mut().zip(pixels) {
                sum.iter_mut()
                    .zip(pixel)
                    .for_each(|(sum, value)| *sum += value * weight);
            }
        }
        for (pixel, sum) in line.iter_mut().zip(sums) {
            *pixel = u32::from_le_bytes(sum.map(|it| it.round() as u8));
        }
    }
    result
}

/// Puts a color behind what is transparent, already multiplied with its opacity.
pub fn on_color(picture: &mut Picture, color: u32) {
    if !picture.is_opaque {
        picture
            .pixels
            .iter_mut()
            .for_each(|pixel| *pixel = over(*pixel, color));
        picture.is_opaque = color >> 24 == 0xff;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checked(width: i32, height: i32) -> Picture {
        let mut picture = Picture::new(width, height);
        for (at, pixel) in picture.pixels.iter_mut().enumerate() {
            let is_white = (at as i32 % width + at as i32 / width) % 2 == 0;
            *pixel = if is_white { 0xffff_ffff } else { 0xff00_0000 };
        }
        picture.is_opaque = true;
        picture
    }

    #[test]
    fn sizes_change() {
        let picture = checked(64, 64);
        assert_eq!(scaled(&picture, 64, 64).pixels, picture.pixels);
        // Many small fields are gray from far away.
        let small = scaled(&picture, 8, 4);
        for pixel in &small.pixels {
            assert_eq!(pixel >> 24, 0xff);
            assert!((pixel & 0xff).abs_diff(127) < 6, "{pixel:x}");
        }
        let one = Picture {
            pixels: vec![0xff12_3456].into(),
            ..Picture::new(1, 1)
        };
        assert!(
            scaled(&one, 9, 5)
                .pixels
                .iter()
                .all(|it| *it == 0xff12_3456)
        );
        assert!(scaled(&one, 0, 5).pixels.is_empty());
        assert!(
            scaled(&Picture::new(0, 0), 3, 3)
                .pixels
                .iter()
                .all(|it| *it == 0)
        );
    }

    #[test]
    fn the_middle_covers_an_area() {
        // Three columns, of which only the one in the middle is seen.
        let mut wide = Picture::new(30, 10);
        for (at, pixel) in wide.pixels.iter_mut().enumerate() {
            *pixel = [0xffff_0000, 0xff00_ff00, 0xff00_00ff][at % 30 / 10];
        }
        let square = covering(&wide, 10, 10);
        assert!(square.pixels.iter().all(|it| *it == 0xff00_ff00));
    }

    #[test]
    fn files_are_read() {
        let path = std::env::temp_dir().join(format!("ristux-picture-{}", std::process::id()));
        let file = File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(file, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[1, 2, 3, 255, 255, 0, 0, 0])
            .unwrap();
        writer.finish().unwrap();
        let picture = read(&path).unwrap();
        assert_eq!((picture.width, picture.height), (2, 1));
        assert_eq!(picture.pixels, [0xff01_0203, 0]);
        assert!(!picture.is_opaque);
        // Anything else is an error, and no more than that.
        let bytes = std::fs::read(&path).unwrap();
        for text in [
            &bytes[..bytes.len() - 20],
            &bytes[..9],
            b"text",
            b"",
            &[0xff, 0xd8, 0xff, 0],
        ] {
            std::fs::write(&path, text).unwrap();
            assert!(read(&path).is_err());
        }
        let _ = std::fs::remove_file(&path);
    }
}
