//! Changes the rate of sound with a windowed sinc filter: for each frame of the result, the
//! frames of the source around it count as much as the filter says at their distance.

use alloc::{collections::VecDeque, vec, vec::Vec};

/// Left and right.
pub type Frame = [i16; 2];

/// How far the filter reaches, in frames of the slower rate.
const REACH: usize = 12;
/// Values of the filter for each of them.
const FINENESS: usize = 256;
const ONE: i64 = 1 << 15;
/// Positions have 32 bits after the point.
const WHOLE: u64 = 1 << 32;

/// One half of the filter, which is symmetrical.
static FILTER: [i16; REACH * FINENESS + 1] = make_filter();

const PI: f64 = core::f64::consts::PI;

const fn sine(angle: f64) -> f64 {
    let mut x = angle % (2.0 * PI);
    if x > PI {
        x -= 2.0 * PI;
    }
    let (mut term, mut sum, mut n) = (x, x, 1.0);
    while n < 25.0 {
        term *= -x * x / ((n + 1.0) * (n + 2.0));
        sum += term;
        n += 2.0;
    }
    sum
}

const fn make_filter() -> [i16; REACH * FINENESS + 1] {
    // A little below the highest pitch that the slower rate can have, because the filter is
    // not infinitely steep.
    const CUT: f64 = 0.92;
    let mut filter = [0; REACH * FINENESS + 1];
    let mut index = 0;
    while index < filter.len() {
        let distance = index as f64 / FINENESS as f64;
        let angle = PI * distance * CUT;
        let sinc = if index == 0 { 1.0 } else { sine(angle) / angle };
        // The window of Blackman.
        let place = PI * distance / REACH as f64;
        let window = 0.42 + 0.5 * sine(place + PI / 2.0) + 0.08 * sine(2.0 * place + PI / 2.0);
        filter[index] = (sinc * window * CUT * (ONE - 1) as f64) as i16;
        index += 1;
    }
    filter
}

pub struct Resampler {
    from: u32,
    to: u32,
    /// How far one frame of the result is from the next one, in frames of the source.
    step: u64,
    /// The place of the next frame of the result, from the start of `waiting`.
    place: u64,
    waiting: VecDeque<Frame>,
    /// Frames of the source on each side that one frame of the result needs.
    reach: usize,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Self {
        let (from, to) = (from.max(1), to.max(1));
        let reach = if from == to {
            0
        } else {
            (REACH as u64 * u64::from(from.max(to))).div_ceil(to.into()) as usize
        };
        Self {
            from,
            to,
            step: (u64::from(from) << 32) / u64::from(to),
            place: (reach as u64) << 32,
            waiting: vec![[0; 2]; reach].into(),
            reach,
        }
    }

    pub fn rates(&self) -> (u32, u32) {
        (self.from, self.to)
    }

    /// How many more frames of the source are needed for so many of the result.
    pub fn wants(&self, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let last = self.place + self.step * (count as u64 - 1);
        ((last >> 32) as usize + self.reach + 1).saturating_sub(self.waiting.len())
    }

    pub fn add(&mut self, frames: impl IntoIterator<Item = Frame>) {
        self.waiting.extend(frames);
    }

    /// How many frames of the result are possible with what has been added.
    pub fn available(&self) -> usize {
        let usable = self.waiting.len().saturating_sub(self.reach) as u64;
        // The last one must be before the end of this.
        let end = usable << 32;
        end.saturating_sub(self.place).div_ceil(self.step) as usize
    }

    /// Makes so many frames, or as many as are possible.
    pub fn take(&mut self, count: usize) -> Vec<Frame> {
        let count = count.min(self.available());
        let mut output = Vec::with_capacity(count);
        if self.reach == 0 {
            output.extend(self.waiting.drain(..count));
            return output;
        }
        // Distances count in frames of the slower rate.
        let slower = u64::from(self.from.max(self.to));
        let scale = (FINENESS as u64 * u64::from(self.to) << 16) / slower;
        let gain = ONE * i64::from(self.to) / slower as i64;
        for _ in 0..count {
            let middle = (self.place >> 32) as usize;
            let mut sums = [0i64; 2];
            let first = (middle + 1).saturating_sub(self.reach);
            let around = self.waiting.range(first..=middle + self.reach);
            for (index, frame) in (first as u64..).zip(around) {
                let distance = (index << 32).abs_diff(self.place);
                // In steps of the filter, rounded.
                let position = ((distance >> 16) * scale + (WHOLE >> 1)) >> 32;
                let Some(weight) = FILTER.get(position as usize) else {
                    continue;
                };
                for (sum, value) in sums.iter_mut().zip(frame) {
                    *sum += i64::from(*value) * i64::from(*weight);
                }
            }
            output.push(sums.map(|sum| clamp((sum >> 15) * gain >> 15)));
            self.place += self.step;
        }
        // What all later frames are too far away from.
        let unused = ((self.place >> 32) as usize).saturating_sub(self.reach);
        let unused = unused.min(self.waiting.len());
        self.waiting.drain(..unused);
        self.place -= (unused as u64) << 32;
        output
    }
}

pub fn clamp(value: i64) -> i16 {
    value.clamp(i16::MIN.into(), i16::MAX.into()) as i16
}

pub fn self_test() -> bool {
    // A tone of 1 kHz must keep its pitch and strength. Its strength at a pitch is the length
    // of the sum with a sine and a cosine.
    let tone = |rate: u32, count: usize| -> Vec<Frame> {
        let sample = |index: usize| {
            let phase = (index as u64 * 1000 * 4096 / u64::from(rate) % 4096) as usize;
            let value = WAVE[phase] / 2;
            [value, -value]
        };
        (0..count).map(sample).collect()
    };
    let strength = |frames: &[Frame], rate: u32| -> (i64, i64) {
        let (mut with_sine, mut with_cosine, mut power) = (0i64, 0i64, 0i64);
        for (index, frame) in frames.iter().enumerate() {
            let phase = (index as u64 * 1000 * 4096 / u64::from(rate) % 4096) as usize;
            let value = i64::from(frame[0]);
            with_sine += value * i64::from(WAVE[phase]);
            with_cosine += value * i64::from(WAVE[(phase + 1024) % 4096]);
            power += value * value;
        }
        let count = frames.len() as i64;
        let parts = [with_sine, with_cosine].map(|sum| sum / count >> 14);
        // The square of the strength of the tone, and that of everything.
        (parts[0] * parts[0] + parts[1] * parts[1], 2 * power / count)
    };
    [
        (44_100, 48_000),
        (48_000, 44_100),
        (8_000, 48_000),
        (96_000, 48_000),
        (48_000, 48_000),
    ]
    .iter()
    .all(|(from, to)| {
        let mut resampler = Resampler::new(*from, *to);
        let mut result = Vec::new();
        let mut source = tone(*from, *from as usize / 2).into_iter();
        while result.len() < *to as usize / 4 {
            let wanted = resampler.wants(480);
            resampler.add(source.by_ref().take(wanted));
            let part = resampler.take(480);
            if part.len() != 480 {
                return false;
            }
            result.extend(part);
        }
        // Without the start, where the filter still sees the silence before.
        let (of_tone, of_all) = strength(&result[1200..], *to);
        let expected = 16_383i64 * 16_383;
        let is_mirrored = result.iter().all(|[left, right]| (left + right).abs() <= 2);
        // Within 1%, and nothing else that is stronger than -40 dB.
        (of_tone - expected).abs() < expected / 50
            && (of_all - of_tone).abs() < expected / 50
            && is_mirrored
    })
}

/// One turn of a sine, for tests.
static WAVE: [i16; 4096] = {
    let mut wave = [0; 4096];
    let mut index = 0;
    while index < wave.len() {
        wave[index] = (sine(2.0 * PI * index as f64 / 4096.0) * 32_767.0) as i16;
        index += 1;
    }
    wave
};
