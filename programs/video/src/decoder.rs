//! Turns the parts of a file into pictures, in the order in which they are shown.

use std::sync::Arc;

use ristux_gpu::Device;

use crate::{
    Problem, Result,
    engine::{Engine, Picture, Piece, Reference, Surface},
    memory::Memory,
    parameters::{Film, Group},
    slice::{Slice, group_of},
};

/// How many pictures others may hold at the same time, apart from those that the decoder needs
const HELD: usize = 8;
/// So many damaged pictures after each other are too many.
const MOST_DAMAGED: u32 = 60;

/// A picture to show
#[derive(Clone)]
pub struct Frame {
    pub surface: Arc<Surface>,
    /// When it is shown, in the unit of the file
    pub time: i64,
    /// The first pixel that is shown, and how many there are
    pub start: (u32, u32),
    pub size: (u32, u32),
    /// The shape of a pixel: its width and height
    pub pixel: (u32, u32),
    /// Whether 0 is black and 255 white, and not 16 and 235
    pub is_full_range: bool,
    /// How to get red, green, and blue: 1 for HD, 9 for UHD, and others for older films
    pub matrix: u8,
}

impl Frame {
    /// How it looks with square pixels
    pub fn seen_size(&self) -> (u32, u32) {
        (self.size.0 * self.pixel.0 / self.pixel.1, self.size.1)
    }
}

type Shared = Arc<Surface>;

impl PartialEq for Surface {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

pub struct Decoder {
    engine: Engine,
    films: Vec<(u32, Film)>,
    groups: Vec<(u32, Group)>,
    /// The one that the memory and the surfaces are for
    film: Option<Film>,
    /// How many bytes the length of each part has
    len_bytes: usize,
    memory: Memory<Shared>,
    surfaces: Vec<Shared>,
    names: u16,
    /// Pictures that are shown later than others that may come, with their place in the order
    waiting: Vec<((u64, i32), Frame)>,
    /// When they are shown, the earliest first. Some files only say when a picture is decoded, so only
    /// the stream knows which one belongs to which.
    times: Vec<i64>,
    /// Nothing refers to pictures from before that are not there.
    has_begun: bool,
    damaged: u32,
}

/// Replaces what has the same number.
fn put<T>(all: &mut Vec<(u32, T)>, (id, new): (u32, T)) {
    all.retain(|(old, _)| *old != id);
    all.push((id, new));
}

fn get<T: Clone>(all: &[(u32, T)], id: u32) -> Result<T> {
    let found = all.iter().find(|(it, _)| *it == id);
    found.map(|(_, it)| it.clone()).ok_or(Problem::Damaged)
}

/// The parts of what a file has for one moment, which each have their length ahead
fn split(mut rest: &[u8], len_bytes: usize) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (len, after) = rest.split_at_checked(len_bytes)?;
        let len = len.iter().fold(0, |sum, it| sum << 8 | usize::from(*it));
        let (part, after) = after.split_at(len.min(after.len()));
        rest = after;
        Some(part)
    })
}

/// So many parts, each with two bytes for its length ahead, and what comes after them
fn parts(mut rest: &[u8], count: u8) -> Result<(Vec<&[u8]>, &[u8])> {
    let mut parts = Vec::new();
    for _ in 0..count {
        let [high, low, after @ ..] = rest else {
            return Err(Problem::Damaged);
        };
        let len = usize::from(*high) << 8 | usize::from(*low);
        let (part, after) = after.split_at_checked(len).ok_or(Problem::Damaged)?;
        parts.push(part);
        rest = after;
    }
    Ok((parts, rest))
}

impl Decoder {
    /// `facts` is what the file says about the stream (`AVCDecoderConfigurationRecord`).
    pub fn new(device: Arc<Device>, facts: &[u8]) -> Result<Self> {
        let mut decoder = Self {
            engine: Engine::new(device)?,
            films: Vec::new(),
            groups: Vec::new(),
            film: None,
            len_bytes: 4,
            memory: Memory::new(),
            surfaces: Vec::new(),
            names: 0,
            waiting: Vec::new(),
            times: Vec::new(),
            has_begun: false,
            damaged: 0,
        };
        decoder.read_facts(facts)?;
        Ok(decoder)
    }

    fn read_facts(&mut self, facts: &[u8]) -> Result<()> {
        let [_, _, _, _, len_bytes, films, rest @ ..] = facts else {
            return Err(Problem::Damaged);
        };
        self.len_bytes = usize::from(len_bytes & 3) + 1;
        let (films, rest) = parts(rest, films & 0x1f)?;
        for part in films {
            put(&mut self.films, Film::read(part)?);
        }
        let (count, rest) = rest.split_first().ok_or(Problem::Damaged)?;
        for part in parts(rest, *count)?.0 {
            put(&mut self.groups, Group::read(part)?);
        }
        if self.films.is_empty() || self.groups.is_empty() {
            return Err(Problem::Damaged);
        }
        Ok(())
    }

    /// The size of the pictures, before any is there
    pub fn size(&self) -> (u32, u32) {
        self.films.first().map_or((0, 0), |(_, film)| shown(film).1)
    }

    /// Decodes everything that a file has for one moment, and returns the pictures that nothing can
    /// come before any more. A damaged one is left out.
    pub fn decode(&mut self, bytes: &[u8], time: i64) -> Result<Vec<Frame>> {
        match self.decode_one(bytes, time) {
            Ok(()) => self.damaged = 0,
            Err(Problem::Unknown) => return Err(Problem::Unknown),
            Err(problem) => {
                self.damaged += 1;
                if self.damaged > MOST_DAMAGED {
                    return Err(problem);
                }
            }
        }
        let delay = self.film.as_ref().map_or(0, |film| film.delay);
        let ready = self.waiting.len().saturating_sub(delay);
        Ok(self.show(ready))
    }

    /// Whether decoding can begin with these bytes: nothing after them refers to a picture before, or
    /// the stream says that it recovers here.
    pub fn is_start(&self, bytes: &[u8]) -> bool {
        const RECOVERS: u8 = 6;
        split(bytes, self.len_bytes).any(|part| match part {
            [first, kind, ..] => first & 0x1f == 5 || first & 0x1f == 6 && *kind == RECOVERS,
            _ => false,
        })
    }

    /// The pictures that are left at the end
    pub fn finish(&mut self) -> Vec<Frame> {
        self.show(self.waiting.len())
    }

    fn show(&mut self, count: usize) -> Vec<Frame> {
        let times = self.times.drain(..count);
        let frames = self.waiting.drain(..count);
        let frames = frames.zip(times);
        frames
            .map(|((_, frame), time)| Frame { time, ..frame })
            .collect()
    }

    /// Forgets everything, because the next picture is from somewhere else.
    pub fn restart(&mut self) {
        self.waiting.clear();
        self.times.clear();
        self.memory.restart();
        self.has_begun = false;
        self.damaged = 0;
    }

    fn decode_one(&mut self, bytes: &[u8], time: i64) -> Result<()> {
        let mut parts = Vec::new();
        for part in split(bytes, self.len_bytes) {
            match part.first().map(|it| it & 0x1f) {
                Some(1 | 5) => parts.push(part),
                Some(7) => put(&mut self.films, Film::read(part)?),
                Some(8) => put(&mut self.groups, Group::read(part)?),
                // Divided slices, which are only for broken lines
                Some(2..=4) => return Err(Problem::Unknown),
                _ => {}
            }
        }
        let Some(first) = parts.first() else {
            return Ok(());
        };
        let group = get(&self.groups, group_of(first)?)?;
        let film = get(&self.films, group.film)?;
        let mut slices = Vec::new();
        for part in parts {
            // Others of the same picture can have other details, but not another film.
            let group = get(&self.groups, group_of(part)?)?;
            if let Some(slice) = Slice::read(part, &film, &group)? {
                slices.push((slice, part));
            }
        }
        slices.sort_by_key(|(slice, _)| slice.first);
        let Some((first, _)) = slices.first().cloned() else {
            return Ok(());
        };
        if self.film.as_ref() != Some(&film) {
            if !first.is_start && self.film.is_some() {
                return Err(Problem::Damaged);
            }
            self.memory.restart();
            self.surfaces.clear();
            self.film = Some(film.clone());
        }
        // Files may also begin with a picture that refers to nothing, but does not say so.
        let is_inside = |(slice, _): &(Slice, &[u8])| slice.kept == [0; 2];
        if !self.has_begun && !slices.iter().all(is_inside) {
            return Ok(());
        }
        self.has_begun = true;

        let order = self.memory.begin(&first, &film)?;
        let target = self.surface(&film)?;
        let kept = &self.memory.kept;
        let references = kept.iter().take(16).map(|kept| Reference {
            surface: &kept.picture,
            order: kept.order,
            is_marked: kept.mark.is_some(),
        });
        let references: Vec<_> = references.collect();
        let pieces = slices.iter().map(|(slice, bytes)| Piece {
            slice,
            lists: self.memory.lists(slice, order, &film),
            bytes,
        });
        let picture = Picture {
            film: &film,
            group: &group,
            target: &target,
            order,
            pieces: pieces.collect(),
            references,
        };
        let result = self.engine.decode(&picture);
        drop(picture);
        let order = (self.memory).end(&first, order, Arc::clone(&target), &film);
        result?;
        let (start, size) = shown(&film);
        let frame = Frame {
            surface: target,
            time,
            start,
            size,
            pixel: film.pixel,
            is_full_range: film.is_full_range,
            matrix: film.matrix,
        };
        let place = (self.memory.era, order[0].min(order[1]));
        let at = self.waiting.partition_point(|(it, _)| *it <= place);
        self.waiting.insert(at, (place, frame));
        let at = self.times.partition_point(|it| *it <= time);
        self.times.insert(at, time);
        Ok(())
    }

    /// Room for a new picture, where possible that of one that nobody needs any more
    fn surface(&mut self, film: &Film) -> Result<Shared> {
        let free = self.surfaces.iter().find(|it| Arc::strong_count(it) == 1);
        if let Some(free) = free {
            return Ok(Arc::clone(free));
        }
        if self.surfaces.len() >= film.most_kept + film.delay + 2 + HELD {
            return Err(std::io::Error::from(std::io::ErrorKind::OutOfMemory).into());
        }
        self.names = self.names.wrapping_add(1) % 0x7fff;
        let new = Arc::new(Surface::new(&self.engine.device, film, self.names)?);
        self.surfaces.push(Arc::clone(&new));
        Ok(new)
    }
}

/// The part of the pictures that is shown: where it begins, and its size
fn shown(film: &Film) -> ((u32, u32), (u32, u32)) {
    let [left, right, top, bottom] = film.hidden;
    let size = (
        film.width * 16 - left - right,
        film.height * 16 - top - bottom,
    );
    ((left, top), size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::slice::Kind;

    /// Goes through a film without decoding the blocks. Returns what comes before each picture.
    fn walk(change: &mut dyn FnMut(&mut [u8])) -> Result<Vec<(Slice, [i32; 2], [Vec<i32>; 2])>> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/film.mp4");
        let mut format = crate::open(path.as_ref()).unwrap();
        let track = &format.tracks()[0];
        let facts = track.codec_params.as_ref().and_then(|it| it.video());
        let facts = &facts.unwrap().extra_data[0].data;
        let (films, rest) = parts(&facts[6..], 1)?;
        let film = Film::read(films[0])?.1;
        let group = Group::read(parts(&rest[1..], 1)?.0[0])?.1;
        let mut memory = Memory::new();
        let mut all = Vec::new();
        while let Ok(Some(mut packet)) = format.next_packet() {
            change(&mut packet.data);
            let mut known = None;
            for part in split(&packet.data, 4) {
                if !part.first().is_some_and(|it| matches!(it & 0x1f, 1 | 5)) {
                    continue;
                }
                let Ok(Some(slice)) = Slice::read(part, &film, &group) else {
                    continue;
                };
                let order = match &known {
                    Some((_, order)) => *order,
                    None => memory.begin(&slice, &film)?,
                };
                let lists = memory.lists(&slice, order, &film);
                let lists = lists.map(|list| {
                    let kept = list.iter().filter_map(|at| memory.kept.get(*at));
                    kept.map(|it| it.order[0]).collect()
                });
                known = Some((slice.clone(), order));
                all.push((slice, order, lists));
            }
            if let Some((slice, order)) = known {
                memory.end(&slice, order, order[0], &film);
                assert!(memory.kept.len() <= film.most_kept);
            }
        }
        Ok(all)
    }

    #[test]
    fn a_whole_film_is_understood() {
        let all = walk(&mut |_| {}).unwrap();
        assert_eq!(all.len(), 30);
        assert!(all[0].0.is_start && all[0].0.kind == Kind::Inside);
        let mut orders: Vec<i32> = all.iter().map(|it| it.1[0]).collect();
        orders.sort_unstable();
        assert_eq!(orders, (0..30).map(|it| it * 2).collect::<Vec<_>>());
        for (slice, order, [first, second]) in &all[1..] {
            assert_eq!(slice.first, 0);
            assert_eq!([first.len(), second.len()], slice.kept);
            // Every picture is between the nearest ones that it refers to.
            assert!(first[0] < order[0]);
            assert!(slice.kind != Kind::Both || second[0] > order[0]);
        }
        assert!(all.iter().any(|it| it.0.kind == Kind::Both));
        assert!(all.iter().any(|it| it.0.weights.is_some()));
    }

    #[test]
    fn a_damaged_film_is_no_reason_to_stop() {
        let mut random = 77_u32;
        for _ in 0..200 {
            let _ = walk(&mut |bytes| {
                for _ in 0..2 {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    let end = bytes.len().min(48);
                    bytes[4 + random as usize % (end - 4)] = (random >> 16) as u8;
                }
            });
        }
    }

    #[test]
    fn wrong_facts_are_refused() {
        assert!(parts(&[0, 3, 1, 2], 1).is_err());
        assert!(parts(&[0], 1).is_err());
        assert_eq!(parts(&[0, 1, 9, 8], 1), Ok((vec![&[9][..]], &[8][..])));
        assert_eq!(split(&[0, 9, 1], 2).collect::<Vec<_>>(), [&[1][..]]);
    }
}
