//! Packs and unpacks data in the usual formats.

pub mod zstd;

use std::io::{self, BufRead, BufReader, Read, Write};

use bzip2::{read::MultiBzDecoder, write::BzEncoder};
use flate2::{Compression, GzBuilder, bufread::MultiGzDecoder, write::GzEncoder};
use lzma_rust2::{XzOptions, XzReader, XzWriter};

use zstd::ZstdWriter;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Gzip,
    Bzip2,
    Xz,
    /// Can only be read.
    Zstd,
}

/// Finds out the format from the first bytes.
pub fn detect(start: &[u8]) -> Option<Format> {
    match start {
        [0x1f, 0x8b, ..] => Some(Format::Gzip),
        [b'B', b'Z', b'h', b'1'..=b'9', ..] => Some(Format::Bzip2),
        [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Some(Format::Xz),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Some(Format::Zstd),
        _ => None,
    }
}

/// Unpacks what is read. Several packed parts can follow each other.
pub fn unpack<'a>(format: Format, input: impl BufRead + 'a) -> io::Result<Box<dyn Read + 'a>> {
    Ok(match format {
        Format::Gzip => Box::new(MultiGzDecoder::new(input)),
        Format::Bzip2 => Box::new(MultiBzDecoder::new(input)),
        Format::Xz => Box::new(XzReader::new(input, true)),
        Format::Zstd => Box::new(Frames {
            input: Some(input),
            current: None,
        }),
    })
}

type Frame<R> = ruzstd::decoding::StreamingDecoder<R, ruzstd::decoding::FrameDecoder>;

/// Reads one frame of `zstd` after the other.
struct Frames<R: BufRead> {
    input: Option<R>,
    current: Option<Box<Frame<R>>>,
}

impl<R: BufRead> Read for Frames<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            if let Some(mut input) = self.input.take() {
                if input.fill_buf()?.is_empty() {
                    self.input = Some(input);
                    return Ok(0);
                }
                let frame = Frame::new(input).map_err(|err| broken(&err.to_string()))?;
                self.current = Some(Box::new(frame));
            }
            let Some(frame) = &mut self.current else {
                return Ok(0);
            };
            let len = frame.read(buffer).map_err(|err| broken(&err.to_string()))?;
            if len == 0 && !buffer.is_empty() {
                let sums = &frame.decoder;
                let (expected, sum) = (
                    sums.get_checksum_from_data(),
                    sums.get_calculated_checksum(),
                );
                if expected.is_some() && expected != sum {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the checksum is wrong",
                    ));
                }
            }
            if len > 0 || buffer.is_empty() {
                return Ok(len);
            }
            self.input = self.current.take().map(|frame| frame.into_inner());
        }
    }
}

/// Says in few words what is wrong with a frame. The library tells it only as text.
fn broken(text: &str) -> io::Error {
    if text.contains("UnexpectedEof") || text.contains("fill whole buffer") {
        return io::Error::new(io::ErrorKind::UnexpectedEof, "premature end");
    }
    let text = if text.contains("MagicNumber") {
        "unsupported format"
    } else {
        "corrupted data"
    };
    io::Error::new(io::ErrorKind::InvalidData, text)
}

/// Reads a file that may be packed in any of the formats.
pub fn unpack_any<'a>(input: impl Read + 'a) -> io::Result<Box<dyn Read + 'a>> {
    let mut input = BufReader::with_capacity(1 << 16, input);
    match detect(input.fill_buf()?) {
        Some(format) => unpack(format, input),
        None => Ok(Box::new(input)),
    }
}

/// Packs what is written. Nothing is complete before `finish`.
pub enum Packer<W: Write> {
    Plain(W),
    Gzip(GzEncoder<W>),
    Bzip2(BzEncoder<W>),
    Xz(Box<XzWriter<W>>),
    Zstd(ZstdWriter<W>),
}

/// The name and the time of the original, which only `gzip` keeps.
#[derive(Default)]
pub struct Original {
    pub name: Vec<u8>,
    pub time: u32,
}

impl<W: Write> Packer<W> {
    pub fn new(format: Option<Format>, level: u32, original: Original, out: W) -> io::Result<Self> {
        Ok(match format {
            None => Self::Plain(out),
            Some(Format::Gzip) => {
                let mut builder = GzBuilder::new().operating_system(3).mtime(original.time);
                if !original.name.is_empty() && !original.name.contains(&0) {
                    builder = builder.filename(original.name);
                }
                Self::Gzip(builder.write(out, Compression::new(level.min(9))))
            }
            Some(Format::Bzip2) => Self::Bzip2(BzEncoder::new(
                out,
                bzip2::Compression::new(level.clamp(1, 9)),
            )),
            Some(Format::Xz) => {
                Self::Xz(Box::new(XzWriter::new(out, XzOptions::with_preset(level))?))
            }
            Some(Format::Zstd) => Self::Zstd(ZstdWriter::new(out, level, None)),
        })
    }

    pub fn finish(self) -> io::Result<W> {
        match self {
            Self::Plain(out) => Ok(out),
            Self::Gzip(packer) => packer.finish(),
            Self::Bzip2(packer) => packer.finish(),
            Self::Xz(packer) => packer.finish(),
            Self::Zstd(packer) => packer.finish(),
        }
    }
}

impl<W: Write> Write for Packer<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(out) => out.write(data),
            Self::Gzip(packer) => packer.write(data),
            Self::Bzip2(packer) => packer.write(data),
            Self::Xz(packer) => packer.write(data),
            Self::Zstd(packer) => packer.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(out) => out.flush(),
            Self::Gzip(packer) => packer.flush(),
            Self::Bzip2(packer) => packer.flush(),
            // A part of it cannot be written earlier without packing it worse.
            Self::Xz(_) | Self::Zstd(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_packed_comes_back() {
        let data: Vec<u8> = (0..200_000_u32)
            .flat_map(|n| (n.wrapping_mul(n) / 7).to_le_bytes())
            .collect();
        for format in [Format::Gzip, Format::Bzip2, Format::Xz] {
            for level in [1, 6, 9] {
                let mut packed = Vec::new();
                for part in data.chunks(500_000) {
                    let mut packer =
                        Packer::new(Some(format), level, Original::default(), Vec::new()).unwrap();
                    packer.write_all(part).unwrap();
                    packed.extend(packer.finish().unwrap());
                }
                assert_eq!(detect(&packed), Some(format));
                let mut result = Vec::new();
                unpack_any(packed.as_slice())
                    .unwrap()
                    .read_to_end(&mut result)
                    .unwrap();
                assert!(result == data, "{format:?} {level}");
            }
        }
    }
}
