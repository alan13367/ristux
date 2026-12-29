//! Reads the sound of a file.

use ristux_language::tr;
use std::{
    error::Error,
    path::{Path, PathBuf},
};

use ristux_toolkit::drawing::{paint::Picture, pictures};
use symphonia::core::{
    codecs::audio::{AudioDecoder, AudioDecoderOptions},
    errors::Error as Problem,
    formats::{FormatReader, SeekMode, SeekTo, TrackType},
    meta::{MetadataRevision, StandardTag, StandardVisualKey},
    units::{Time, TimeBase},
};

use ristux_video as film;

/// How many damaged packets may follow each other.
const MOST_DAMAGED: u32 = 200;
/// Where there is no sound, this many samples with zeros come at once.
const SILENCE: usize = 1024;
const SILENT_RATE: u32 = 48_000;

/// What the file says about itself.
#[derive(Default)]
pub struct About {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub cover: Option<Picture>,
    /// In seconds, if it is known.
    pub length: Option<f64>,
    pub film: Pictures,
}

/// Whether the file has a film, too
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Pictures {
    #[default]
    None,
    /// There is no decoder for it.
    Unknown,
    /// With its width and height
    Known(u32, u32),
}

pub struct Track {
    path: PathBuf,
    format: Box<dyn FormatReader>,
    /// Films can be silent.
    decoder: Option<Box<dyn AudioDecoder>>,
    /// Of the sound, or of the film without any
    number: u32,
    base: Option<TimeBase>,
    pub about: About,
    pub rate: u32,
    samples: Vec<f32>,
    /// Two channels, one after the other.
    pairs: Vec<[f32; 2]>,
    /// Not all readers can go back after the end.
    has_ended: bool,
    /// Where the next samples are, in seconds.
    pub position: f64,
    /// The last picture of a film without sound that was found
    silent_until: f64,
}

impl About {
    fn add(&mut self, revision: &MetadataRevision) {
        for tag in revision
            .media
            .tags
            .iter()
            .filter_map(|tag| tag.std.as_ref())
        {
            let (place, text) = match tag {
                StandardTag::TrackTitle(text) => (&mut self.title, text),
                StandardTag::Artist(text) => (&mut self.artist, text),
                StandardTag::Album(text) => (&mut self.album, text),
                _ => continue,
            };
            let text: String = text.chars().filter(|it| !it.is_control()).collect();
            if !text.trim().is_empty() {
                *place = Some(text.trim().into());
            }
        }
        if self.cover.is_none() {
            let visuals = &revision.media.visuals;
            let is_front = |it: &&_| {
                let it: &symphonia::core::meta::Visual = it;
                it.usage == Some(StandardVisualKey::FrontCover)
            };
            let cover = visuals.iter().find(is_front).or(visuals.first());
            self.cover = cover.and_then(|it| pictures::from_bytes(&it.data).ok());
        }
    }
}

impl Track {
    pub fn open(path: &Path) -> Result<Self, Box<dyn Error>> {
        if !path.metadata()?.is_file() {
            return Err(tr!("this is no file").into());
        }
        let mut format = film::open(path).map_err(|error| match error {
            Problem::Unsupported(_) => tr!("this format is not known").into(),
            error => Box::<dyn Error>::from(error),
        })?;
        let mut about = About::default();
        let mut metadata = format.metadata();
        // The last one is the newest.
        while let Some(revision) = metadata.pop() {
            about.add(&revision);
        }
        if let Some(revision) = metadata.current() {
            about.add(revision);
        }
        let pictures = format.default_track(TrackType::Video);
        about.film = match pictures.map(film::size) {
            None => Pictures::None,
            Some(None) => Pictures::Unknown,
            Some(Some((width, height))) => Pictures::Known(width, height),
        };
        let is_film = matches!(about.film, Pictures::Known(..));
        let sound = format.default_track(TrackType::Audio);
        let parameters = |track: &symphonia::core::formats::Track| {
            let parameters = track.codec_params.as_ref()?.audio()?;
            Some(parameters.clone())
        };
        let (track, parameters) = match sound.and_then(|it| Some((it, parameters(it)?))) {
            Some((track, parameters)) => (track, Some(parameters)),
            None => {
                let track = pictures.filter(|_| is_film);
                let problem = match about.film {
                    Pictures::Unknown => tr!("there is no decoder for this film"),
                    _ => tr!("there is no sound in this file"),
                };
                (track.ok_or(problem)?, None)
            }
        };
        let decoder = parameters.as_ref().map(|parameters| {
            symphonia::default::get_codecs()
                .make_audio_decoder(parameters, &AudioDecoderOptions::default())
                .map_err(|_| tr!("there is no decoder for the sound in this file"))
        });
        // A film without its sound is better than none.
        let decoder = match decoder.transpose() {
            Err(_) if is_film => None,
            result => result?,
        };
        let rate = parameters.and_then(|it| it.sample_rate);
        let length = match (track.time_base, track.duration, track.num_frames, rate) {
            (Some(base), Some(duration), ..) => base.calc_duration(duration),
            (_, _, Some(frames), Some(rate)) if rate > 0 => {
                Time::try_from_secs_f64(frames as f64 / f64::from(rate))
            }
            _ => None,
        };
        about.length = length.map(|it| it.as_secs_f64()).filter(|it| *it > 0.0);
        let mut track = Self {
            path: path.into(),
            has_ended: false,
            number: track.id,
            base: track.time_base,
            decoder,
            about,
            rate: 0,
            samples: Vec::new(),
            pairs: Vec::new(),
            position: 0.0,
            silent_until: 0.0,
            format,
        };
        // Only the first samples say how many of them a second has.
        if track.read()?.is_empty() {
            return Err(tr!("there is no sound in this file").into());
        }
        Ok(track)
    }

    /// The samples that were read last.
    pub fn pairs(&self) -> &[[f32; 2]] {
        &self.pairs
    }

    /// Reads the next samples. Without any, this was the end.
    pub fn read(&mut self) -> Result<&[[f32; 2]], Box<dyn Error>> {
        self.pairs.clear();
        // A film without sound goes on for as long as it has pictures.
        if self.decoder.is_none() && self.position < self.silent_until {
            self.be_silent();
        }
        let mut damaged = 0;
        while self.pairs.is_empty() {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                // A file that was cut off ends there.
                Err(Problem::IoError(error))
                    if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                // Some files do not say where they end.
                Err(Problem::DecodeError(_)) if self.position > 0.0 => break,
                Err(error) => return Err(error.into()),
            };
            if packet.track_id != self.number {
                continue;
            }
            let start = self.base.and_then(|base| base.calc_time(packet.pts));
            let Some(decoder) = &mut self.decoder else {
                let start = start.map_or(0.0, |it| it.as_secs_f64());
                self.silent_until = self.silent_until.max(start);
                if self.position < self.silent_until {
                    self.be_silent();
                    break;
                }
                continue;
            };
            match decoder.decode(&packet) {
                Ok(sound) => {
                    let spec = sound.spec();
                    let (rate, channels) = (spec.rate(), spec.channels().count());
                    if !(1000..=768_000).contains(&rate) || channels == 0 {
                        return Err(tr!("the format of the sound makes no sense").into());
                    }
                    self.rate = rate;
                    sound.copy_to_vec_interleaved(&mut self.samples);
                    let frames = self.samples.chunks_exact(channels);
                    self.pairs.extend(frames.map(pair));
                    damaged = 0;
                }
                Err(Problem::DecodeError(why)) => {
                    damaged += 1;
                    if damaged > MOST_DAMAGED {
                        return Err(why.into());
                    }
                }
                Err(error) => return Err(error.into()),
            }
            if let Some(start) = start {
                self.position = start.as_secs_f64().max(0.0);
            }
        }
        self.has_ended = self.pairs.is_empty();
        Ok(&self.pairs)
    }

    fn be_silent(&mut self) {
        self.rate = SILENT_RATE;
        self.pairs.resize(SILENCE, [0.0; 2]);
    }

    /// Goes on somewhere else.
    pub fn seek(&mut self, seconds: f64) -> Result<(), Box<dyn Error>> {
        if self.has_ended {
            let about = std::mem::take(&mut self.about);
            *self = Self::open(&self.path)?;
            self.about = about;
        }
        let end = self.about.length.unwrap_or(f64::MAX);
        let time = Time::try_from_secs_f64(seconds.clamp(0.0, (end - 0.1).max(0.0)));
        let to = SeekTo::Time {
            time: time.ok_or(tr!("there is no such place"))?,
            track_id: Some(self.number),
        };
        self.format.seek(SeekMode::Accurate, to)?;
        if let Some(decoder) = &mut self.decoder {
            decoder.reset();
        }
        self.pairs.clear();
        self.position = seconds.max(0.0);
        self.silent_until = 0.0;
        Ok(())
    }
}

/// What two speakers play of all channels: front left, front right, center, low, and the sides.
fn pair(frame: &[f32]) -> [f32; 2] {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    match *frame {
        [one] => [one, one],
        [left, right] => [left, right],
        [left, right, ref rest @ ..] => {
            let at = |number: usize| rest.get(number).copied().unwrap_or(0.0) * HALF;
            let sum = 1.0 + 2.0 * HALF;
            [(left + at(0) + at(2)) / sum, (right + at(0) + at(3)) / sum]
        }
        [] => [0.0; 2],
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A file with a tone of so many seconds, and with a title.
    pub fn wave(name: &str, seconds: u32) -> PathBuf {
        const RATE: u32 = 8000;
        let mut data = Vec::new();
        for frame in 0..RATE * seconds {
            let value = (frame as f32 * 0.3).sin() * 16000.0;
            data.extend((value as i16).to_le_bytes());
            data.extend(0_i16.to_le_bytes());
        }
        // The title is in a tag before the music, as in MP3 files.
        let mut file = Vec::from(*b"ID3\x03\0\0\0\0\0\x0fTIT2\0\0\0\x05\0\0\0Tone");
        file.extend(b"RIFF");
        file.extend((4 + 24 + 8 + data.len() as u32).to_le_bytes());
        file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
        file.extend(RATE.to_le_bytes());
        file.extend((RATE * 4).to_le_bytes());
        file.extend(b"\x04\0\x10\0");
        file.extend(b"data");
        file.extend((data.len() as u32).to_le_bytes());
        file.extend(data);
        let path = std::env::temp_dir().join(format!("{name}-{}.wav", std::process::id()));
        std::fs::write(&path, file).unwrap();
        path
    }

    #[test]
    fn files_are_read() {
        let path = wave("track", 3);
        let mut track = Track::open(&path).unwrap();
        assert_eq!(track.rate, 8000);
        assert_eq!(track.about.title.as_deref(), Some("Tone"));
        assert!((track.about.length.unwrap() - 3.0).abs() < 0.01);
        let mut count = track.pairs().len();
        assert_eq!(track.pairs()[0], [0.0; 2]);
        assert!(track.pairs()[5][0].abs() > 0.1 && track.pairs()[5][1] == 0.0);
        loop {
            match track.read().unwrap().len() {
                0 => break,
                more => count += more,
            }
        }
        assert_eq!(count, 24000);
        track.seek(2.5).unwrap();
        let mut rest = 0;
        loop {
            match track.read().unwrap().len() {
                0 => break,
                more => rest += more,
            }
        }
        assert!((3500..=5200).contains(&rest), "{rest}");
        std::fs::remove_file(&path).unwrap();
    }

    /// All of these have a tone of 1000 Hz for 2 seconds.
    #[test]
    fn all_formats_are_decoded() {
        for ending in ["mp3", "flac", "m4a", "ogg"] {
            let path = format!("{}/testdata/tone.{ending}", env!("CARGO_MANIFEST_DIR"));
            let mut track = Track::open(Path::new(&path)).unwrap();
            let length = track.about.length.unwrap();
            assert!((length - 2.0).abs() < 0.1, "{ending}: {length}");
            if ending != "m4a" {
                assert_eq!(track.about.title.as_deref(), Some("Tone"), "{ending}");
                assert_eq!(track.about.artist.as_deref(), Some("Ristux"), "{ending}");
            }
            assert_eq!(track.about.cover.is_some(), ending == "mp3");
            let mut left = Vec::new();
            while !track.pairs().is_empty() {
                left.extend(track.pairs().iter().map(|pair| pair[0]));
                track.read().unwrap();
            }
            let rate = track.rate as usize;
            assert!(left.len().abs_diff(2 * rate) < rate / 10, "{ending}");
            // The tone goes up through zero 1000 times in a second.
            let middle = &left[rate / 2..rate / 2 + rate];
            let ups = middle.windows(2).filter(|it| it[0] <= 0.0 && it[1] > 0.0);
            assert!(ups.count().abs_diff(1000) < 5, "{ending}");
            let loudest = middle.iter().fold(0.0_f32, |most, it| most.max(it.abs()));
            assert!((loudest - 0.49).abs() < 0.06, "{ending}: {loudest}");
            track.seek(1.0).unwrap();
            assert!(!track.read().unwrap().is_empty(), "{ending}");
            assert!((track.position - 1.0).abs() < 0.2, "{ending}");
        }
    }

    #[test]
    fn other_files_are_refused() {
        let path = std::env::temp_dir().join(format!("no-track-{}", std::process::id()));
        for bytes in [&b""[..], b"text\n", &[0xff; 9000]] {
            std::fs::write(&path, bytes).unwrap();
            assert!(Track::open(&path).is_err());
        }
        std::fs::remove_file(&path).unwrap();
        assert!(Track::open(&path).is_err());
    }

    #[test]
    fn all_channels_are_heard() {
        assert_eq!(pair(&[0.5]), [0.5; 2]);
        assert_eq!(pair(&[0.5, 0.2]), [0.5, 0.2]);
        for channel in [0, 1, 2, 4, 5] {
            let mut frame = [0.0; 6];
            frame[channel] = 1.0;
            assert!(pair(&frame).iter().any(|it| *it > 0.2), "{channel}");
        }
        assert!(pair(&[1.0; 8]).iter().all(|it| *it <= 1.0));
    }
}
