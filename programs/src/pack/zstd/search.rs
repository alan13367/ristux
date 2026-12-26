//! Finds what was there before.

/// Matches with fewer bytes cost more than they save.
const LEAST: usize = 4;

/// The same for one of the last distances, which needs almost no bits.
const LEAST_REPEATED: usize = 3;

const NONE: u32 = u32::MAX;

/// How much work goes into the search.
#[derive(Clone, Copy)]
pub struct Effort {
    /// How many earlier places are looked at.
    tries: usize,
    /// How many of the next bytes are tried, too, before a match is taken.
    ahead: usize,
    /// How much is packed at once. Nothing is found over longer distances.
    pub chunk: usize,
}

impl Effort {
    pub fn new(level: u32) -> Self {
        let (tries, ahead, chunk) = match level {
            0..=1 => (2, 0, 2 << 20),
            2..=3 => (8, 1, 4 << 20),
            4..=6 => (16, 1, 4 << 20),
            7..=12 => (48, 2, 8 << 20),
            13..=18 => (160, 2, 8 << 20),
            _ => (640, 2, 8 << 20),
        };
        Self {
            tries,
            ahead,
            chunk,
        }
    }
}

/// Literals, and then something that was there before.
#[derive(Clone, Copy)]
pub struct Sequence {
    pub literals: u32,
    pub len: u32,
    /// 1 to 3 for one of the last distances, or the distance and 3.
    pub distance: u32,
}

/// The last three distances.
#[derive(Clone, Copy)]
pub struct Recent([usize; 3]);

impl Default for Recent {
    fn default() -> Self {
        Self([1, 4, 8])
    }
}

impl Recent {
    /// Those that have a short name, which is another one directly after a match.
    fn choices(self, has_literals: bool) -> [usize; 3] {
        let [a, b, c] = self.0;
        if has_literals {
            [a, b, c]
        } else {
            [b, c, a - 1]
        }
    }

    fn name(&mut self, distance: usize, has_literals: bool) -> u32 {
        let choices = self.choices(has_literals);
        let [a, b, c] = self.0;
        let place = choices.iter().position(|it| *it == distance);
        self.0 = match place.map(|it| it + usize::from(!has_literals)) {
            Some(0) => [a, b, c],
            Some(1) => [b, a, c],
            _ => [distance, a, b],
        };
        place.map_or(distance as u32 + 3, |it| it as u32 + 1)
    }
}

#[derive(Clone, Copy)]
struct Match {
    len: usize,
    distance: usize,
    /// How much it saves, less what it costs.
    score: i64,
}

/// Has a list of the earlier places for each hash.
pub struct Search<'a> {
    data: &'a [u8],
    effort: Effort,
    /// The last place for each hash, and for each place the one before.
    heads: Vec<u32>,
    before: Vec<u32>,
    pub recent: Recent,
}

/// How many bytes are the same at the start.
fn common(a: &[u8], b: &[u8]) -> usize {
    let mut len = 0;
    while let (Some(a), Some(b)) = (a[len..].first_chunk(), b[len..].first_chunk()) {
        let differs = u64::from_le_bytes(*a) ^ u64::from_le_bytes(*b);
        if differs != 0 {
            return len + differs.trailing_zeros() as usize / 8;
        }
        len += 8;
    }
    let rest = a[len..].iter().zip(&b[len..]);
    len + rest.take_while(|(a, b)| a == b).count()
}

impl<'a> Search<'a> {
    pub fn new(data: &'a [u8], effort: Effort) -> Self {
        let size = data.len().next_power_of_two().clamp(1 << 8, 1 << 18);
        Self {
            data,
            effort,
            heads: vec![NONE; size],
            before: Vec::with_capacity(data.len()),
            recent: Recent::default(),
        }
    }

    fn hash(&self, at: usize) -> usize {
        let bytes = self.data[at..]
            .first_chunk()
            .map_or(0, |it| u32::from_le_bytes(*it));
        (bytes.wrapping_mul(2_654_435_761) >> (32 - self.heads.len().ilog2())) as usize
    }

    /// Puts all places before `end` into the lists.
    fn learn(&mut self, end: usize) {
        let end = end.min(self.data.len().saturating_sub(LEAST - 1));
        for place in self.before.len()..end {
            let hash = self.hash(place);
            self.before.push(self.heads[hash]);
            self.heads[hash] = place as u32;
        }
    }

    /// The best match for what is between `at` and `end`.
    fn find(&mut self, at: usize, end: usize, has_literals: bool) -> Option<Match> {
        let rest = &self.data[at..end];
        let mut best: Option<Match> = None;
        for distance in self.recent.choices(has_literals) {
            if distance == 0 || distance > at {
                continue;
            }
            let len = common(&self.data[at - distance..], rest);
            let score = 4 * len as i64 - 1;
            if len >= LEAST_REPEATED && best.is_none_or(|it| score > it.score) {
                best = Some(Match {
                    len,
                    distance,
                    score,
                });
            }
        }
        if rest.len() < LEAST || best.is_some_and(|it| it.len == rest.len()) {
            return best;
        }
        self.learn(at);
        let mut place = self.heads[self.hash(at)];
        for _ in 0..self.effort.tries {
            if place == NONE {
                break;
            }
            let from = place as usize;
            place = self.before[from];
            // Only one that is longer is worth to be compared.
            let len = best.map_or(0, |it| it.len);
            if len >= rest.len() {
                break;
            }
            if self.data[from + len] != rest[len] {
                continue;
            }
            let (len, distance) = (common(&self.data[from..], rest), at - from);
            // Far places need more bits.
            let score = 4 * len as i64 - i64::from((distance + 3).ilog2());
            if len >= LEAST && score > best.map_or(LEAST as i64, |it| it.score) {
                best = Some(Match {
                    len,
                    distance,
                    score,
                });
                if len > 1 << 11 {
                    break;
                }
            }
        }
        best
    }

    /// Goes through the block between `start` and `end`. Returns its sequences and all literals.
    pub fn block(&mut self, start: usize, end: usize) -> (Vec<Sequence>, Vec<u8>) {
        let mut sequences = Vec::new();
        let mut literals = Vec::with_capacity(end - start);
        let (mut at, mut done) = (start, start);
        while at < end {
            let Some(mut found) = self.find(at, end, at > done) else {
                // Faster through what seems to have no repetitions.
                at += 1 + ((at - done) >> 8);
                continue;
            };
            let mut place = at;
            let mut step = 1;
            // A better one can begin a little later.
            while step <= self.effort.ahead && place + step < end && found.len < 256 {
                match self.find(place + step, end, true) {
                    Some(next) if next.score > found.score + 1 + 3 * step as i64 => {
                        (place, found) = (place + step, next);
                        step = 1;
                    }
                    _ => step += 1,
                }
            }
            let count = place - done;
            literals.extend_from_slice(&self.data[done..place]);
            sequences.push(Sequence {
                literals: count as u32,
                len: found.len as u32,
                distance: self.recent.name(found.distance, count > 0),
            });
            at = place + found.len;
            done = at;
        }
        literals.extend_from_slice(&self.data[done..end]);
        self.learn(end);
        (sequences, literals)
    }

    /// Goes over a block that has the same byte everywhere.
    pub fn skip(&mut self, end: usize) {
        while self.before.len() < end {
            self.before.push(NONE);
        }
    }
}
