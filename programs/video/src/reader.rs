//! Reads films from files.

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use ristux_gpu::Device;
use symphonia::core::{
    codecs::video::well_known::CODEC_ID_H264,
    codecs::video::well_known::extra_data::VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, Track, TrackType, probe::Hint},
    io::MediaSourceStream,
    meta::MetadataOptions,
    units::{Time, TimeBase},
};

use crate::{Decoder, Frame, Problem, Result};

/// How far to go back for a picture that does not refer to others, in seconds
const BACK: [f64; 7] = [0.0, 1.0, 3.0, 9.0, 27.0, 81.0, f64::INFINITY];

pub fn open(path: &Path) -> symphonia::core::errors::Result<Box<dyn FormatReader>> {
    let stream = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut hint = Hint::new();
    if let Some(ending) = path.extension().and_then(|it| it.to_str()) {
        hint.with_extension(ending);
    }
    symphonia::default::get_probe().probe(
        &hint,
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    )
}

/// What a decoder needs to know of a film. Nothing, if there is none for it.
fn facts(track: &Track) -> Option<&[u8]> {
    let film = track.codec_params.as_ref()?.video()?;
    let mut facts = film.extra_data.iter();
    let facts = facts.find(|it| it.id == VIDEO_EXTRA_DATA_ID_AVC_DECODER_CONFIG)?;
    (film.codec == CODEC_ID_H264).then_some(&facts.data)
}

/// The size of a film, if it can be shown
pub fn size(track: &Track) -> Option<(u32, u32)> {
    let device = Device::open_for_videos().ok()?;
    let decoder = Decoder::new(device, facts(track)?).ok()?;
    Some(decoder.size())
}

/// Reads and decodes the pictures of a file.
pub struct Reader {
    path: PathBuf,
    /// Not all formats can go back after the end.
    has_ended: bool,
    format: Box<dyn FormatReader>,
    track: u32,
    base: TimeBase,
    decoder: Decoder,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let format = open(path).map_err(|_| Problem::Unknown)?;
        let track = format.default_track(TrackType::Video);
        let track = track.ok_or(Problem::Unknown)?;
        let device = Device::open_for_videos()?;
        let decoder = Decoder::new(device, facts(track).ok_or(Problem::Unknown)?)?;
        let (track, base) = (track.id, track.time_base.ok_or(Problem::Unknown)?);
        Ok(Self {
            path: path.into(),
            has_ended: false,
            format,
            track,
            base,
            decoder,
        })
    }

    fn seconds(&self, time: i64) -> f64 {
        let time = self.base.calc_time(time.into());
        time.map_or(0.0, |it| it.as_secs_f64())
    }

    fn timed(&self, frames: Vec<Frame>) -> Vec<(f64, Frame)> {
        let frames = frames.into_iter();
        frames
            .map(|frame| (self.seconds(frame.time), frame))
            .collect()
    }

    /// Decodes a bit more, and returns the pictures that are complete, with their time in seconds.
    /// Nothing comes after the end.
    pub fn next(&mut self) -> Result<Option<Vec<(f64, Frame)>>> {
        self.next_with(|bytes| bytes)
    }

    /// The same for a check, which changes something before.
    pub fn next_with(
        &mut self,
        change: impl FnOnce(Box<[u8]>) -> Box<[u8]>,
    ) -> Result<Option<Vec<(f64, Frame)>>> {
        let Some((time, bytes)) = self.part() else {
            return Ok(None);
        };
        let frames = self.decoder.decode(&change(bytes), time)?;
        Ok(Some(self.timed(frames)))
    }

    /// The pictures that are left at the end
    pub fn finish(&mut self) -> Vec<(f64, Frame)> {
        let frames = self.decoder.finish();
        self.timed(frames)
    }

    /// The time of the next part of the film, and its bytes. A file that was cut off ends there.
    fn part(&mut self) -> Option<(i64, Box<[u8]>)> {
        loop {
            let Ok(Some(packet)) = self.format.next_packet() else {
                self.has_ended = true;
                return None;
            };
            if packet.track_id == self.track {
                return Some((packet.pts.get(), packet.data));
            }
        }
    }

    fn go_to(&mut self, seconds: f64) -> bool {
        if self.has_ended {
            let Ok(format) = open(&self.path) else {
                return false;
            };
            (self.format, self.has_ended) = (format, false);
        }
        let to = Time::try_from_secs_f64(seconds).map(|time| SeekTo::Time {
            time,
            track_id: Some(self.track),
        });
        to.is_some_and(|to| self.format.seek(SeekMode::Accurate, to).is_ok())
    }

    /// Goes to the last picture before a moment that does not refer to others.
    pub fn seek(&mut self, seconds: f64) {
        self.decoder.restart();
        for back in BACK {
            let from = (seconds - back).max(0.0);
            if !self.go_to(from) {
                continue;
            }
            let mut found = None;
            while let Some((time, bytes)) = self.part() {
                let time = self.seconds(time);
                if time > seconds && found.is_some() || time > seconds.max(from) + 1.0 {
                    break;
                }
                if time <= seconds && self.decoder.is_start(&bytes) {
                    found = Some(time);
                }
            }
            if let Some(found) = found {
                self.go_to(found);
                return;
            }
        }
        self.go_to(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This file has several clusters, each with a mark for jumps.
    #[test]
    fn times_are_right_after_a_jump() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/jumps.mkv");
        let mut format = open(&path).unwrap();
        let track = format.default_track(TrackType::Video).unwrap().id;
        let mut all = Vec::new();
        while let Ok(Some(packet)) = format.next_packet() {
            all.push((packet.pts, packet.data));
        }
        assert_eq!(all.len(), 24);
        for ts in all.iter().map(|it| it.0) {
            let mut format = open(&path).unwrap();
            let to = SeekTo::Timestamp { ts, track_id: track };
            format.seek(SeekMode::Accurate, to).unwrap();
            let first = format.next_packet().unwrap().unwrap();
            assert!(all.contains(&(first.pts, first.data)), "{} for {ts}", first.pts);
        }
    }
}
