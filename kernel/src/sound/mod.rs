//! Sound: the cards, and the thread that mixes what programs play.
//!
//! Each program has a stream with a rate and format of its own. The thread changes them to the
//! rate of the card, adds them up, and gives the card short periods, just before it needs them.

mod resample;
mod stream;

use alloc::{
    boxed::Box,
    format,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use self::resample::Resampler;
pub use self::{
    resample::Frame,
    stream::{Encoding, Format, HIGHEST_RATE, LOWEST_RATE, Stream},
};
use crate::{
    fs::{FsResult, PollReady, VfsError},
    sched::{self, Event},
    sync::{
        mutex::{Mutex, Rank},
        spinlock::SpinLock,
    },
    time::uptime_nanos,
};

/// How far the card is ahead of what can be heard.
const AHEAD_MS: usize = 20;
/// How often to look while something plays, in case an interrupt gets lost, and otherwise.
const SHORT: u64 = 5_000_000;
const LONG: u64 = 60_000_000_000;
/// How long a card may do nothing although it should.
const PATIENCE: u64 = 3_000_000_000;

/// Volumes go from 0 to this.
pub const LOUDEST: u8 = 100;

/// What a driver does to play sound.
pub trait Player: Send {
    fn rate(&self) -> u32;

    /// How many frames `play` wants at a time: some milliseconds.
    fn period(&self) -> usize;

    /// How many frames were given to the card and have not been played yet.
    fn queued(&mut self) -> usize;

    /// Queues one period. The first one starts the card.
    fn play(&mut self, frames: &[Frame]);

    /// Nothing more comes for now, and all has been played.
    fn stop(&mut self);

    /// Which card to use if nobody chooses one. The highest wins.
    fn preference(&self) -> u8;

    /// Looks after what happened since the last time, such as a plug that was pulled out.
    fn tend(&mut self) {}
}

/// What a driver does to record sound.
pub trait Recorder: Send {
    fn rate(&self) -> u32;

    fn start(&mut self);

    /// The next frames that have arrived, if there are any.
    fn take(&mut self) -> Option<Vec<Frame>>;

    fn stop(&mut self);
}

/// A card that a driver has found.
pub struct Found {
    pub name: String,
    pub driver: &'static str,
    pub player: Option<Box<dyn Player>>,
    pub recorder: Option<Box<dyn Recorder>>,
}

pub struct Card {
    /// The one in the names in `/dev`.
    pub number: usize,
    pub name: String,
    pub driver: &'static str,
    /// The rates for playing and recording.
    pub rates: [Option<u32>; 2],
    /// For playing and recording: left, right, and whether it is off.
    volumes: [AtomicU32; 2],
    /// Somebody wants to hear everything here, whatever the driver finds best.
    is_chosen: AtomicBool,
    work: Mutex<Work>,
}

/// What the thread for sound uses.
struct Work {
    /// The card was unplugged.
    is_gone: bool,
    player: Option<Box<dyn Player>>,
    recorder: Option<Box<dyn Recorder>>,
    is_playing: bool,
    is_recording: bool,
    /// Since when nothing was played although this many frames were queued, and since when
    /// nothing was recorded.
    stuck: (usize, u64),
    silent_since: u64,
    playing: Vec<Voice>,
    recording: Vec<Voice>,
}

/// A stream on a card.
struct Voice {
    stream: Arc<Stream>,
    /// None after the file was closed. What was written is still played.
    owner: Weak<SoundFile>,
    resampler: Option<Resampler>,
    /// Whether the program did not choose a card, and does not care if it changes.
    is_flexible: bool,
}

/// An open file in `/dev`, for sound or only for volumes.
pub struct SoundFile {
    /// None for the usual card, which can change.
    number: Option<usize>,
    pub playing: Option<Arc<Stream>>,
    pub recording: Option<Arc<Stream>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Playing,
    Recording,
}

static CARDS: SpinLock<Vec<Arc<Card>>> = SpinLock::new(Vec::new());

pub fn all() -> Vec<Arc<Card>> {
    CARDS.lock().clone()
}

pub fn get(number: usize) -> Option<Arc<Card>> {
    all().into_iter().find(|card| card.number == number)
}

/// The card for programs that do not choose one.
pub fn usual(direction: Direction) -> Option<Arc<Card>> {
    let rank = |card: &Arc<Card>| {
        card.rates[direction as usize]?;
        let work = card.work.lock();
        let preference = work.player.as_ref().map_or(0, |player| player.preference());
        let is_chosen = card.is_chosen() && direction == Direction::Playing;
        Some((is_chosen, preference, core::cmp::Reverse(card.number)))
    };
    let cards = all().into_iter();
    let (_, best) = cards
        .filter_map(|card| Some((rank(&card)?, card)))
        .max_by_key(|(rank, _)| *rank)?;
    Some(best)
}

/// Puts a card into use, and returns its number.
pub fn add(found: Found) -> usize {
    // Loud enough to hear, and not so loud that it hurts.
    const USUAL: u32 = LOUDEST as u32 * 7 / 10;
    let volume = |loud: u32| AtomicU32::new(loud | loud << 8);
    let rates = [
        found.player.as_ref().map(|player| player.rate()),
        found.recorder.as_ref().map(|recorder| recorder.rate()),
    ];
    let rate = |rate: Option<u32>| match rate {
        Some(rate) => format!("{rate} Hz"),
        None => String::from("nothing"),
    };
    let mut card = Card {
        number: 0,
        name: found.name,
        driver: found.driver,
        rates,
        volumes: [volume(USUAL), volume(LOUDEST.into())],
        is_chosen: AtomicBool::new(false),
        work: Mutex::new(
            Rank::Sound,
            Work {
                is_gone: false,
                player: found.player,
                recorder: found.recorder,
                is_playing: false,
                is_recording: false,
                stuck: (0, 0),
                silent_since: 0,
                playing: Vec::new(),
                recording: Vec::new(),
            },
        ),
    };
    let card = {
        let mut cards = CARDS.lock();
        let is_used = |number: usize| cards.iter().any(|card| card.number == number);
        card.number = (0..).find(|number| !is_used(*number)).unwrap_or(0);
        let card = Arc::new(card);
        cards.push(card.clone());
        card
    };
    crate::println!(
        "Sound card {}: {}, plays {}, records {}.",
        card.number,
        card.name,
        rate(rates[0]),
        rate(rates[1])
    );
    crate::fs::refresh_sound_devices();
    card.number
}

/// Forgets a card that was unplugged. What did not ask for it goes on somewhere else.
pub fn remove(number: usize) {
    let Some(card) = get(number) else {
        return;
    };
    CARDS.lock().retain(|other| other.number != number);
    let (playing, recording) = {
        let mut work = card.work.lock();
        work.is_gone = true;
        work.player = None;
        work.recorder = None;
        (
            core::mem::take(&mut work.playing),
            core::mem::take(&mut work.recording),
        )
    };
    for (direction, voices) in [
        (Direction::Playing, playing),
        (Direction::Recording, recording),
    ] {
        let next = usual(direction);
        for mut voice in voices {
            match &next {
                Some(next) if voice.is_flexible => {
                    voice.resampler = None;
                    next.work.lock().add(direction, voice);
                }
                _ => voice.stream.leave(),
            }
        }
    }
    crate::println!("Sound card {} removed.", number);
    crate::fs::refresh_sound_devices();
    wake();
}

/// Makes one card the usual one, or none, so that the best is used again.
pub fn choose(number: Option<usize>) {
    for card in all() {
        let is_chosen = number == Some(card.number);
        card.is_chosen.store(is_chosen, Ordering::Relaxed);
    }
    wake();
}

/// What did not ask for a card follows the usual one, which can change while it plays.
fn follow_the_usual() {
    let cards = all();
    if cards.len() < 2 {
        return;
    }
    let Some(best) = usual(Direction::Playing) else {
        return;
    };
    for card in cards.iter().filter(|card| card.number != best.number) {
        let is_leaving = |voice: &mut Voice| voice.is_flexible;
        let voices: Vec<_> = {
            let mut work = card.work.lock();
            work.playing.extract_if(.., is_leaving).collect()
        };
        for mut voice in voices {
            voice.resampler = None;
            best.work.lock().add(Direction::Playing, voice);
        }
    }
}

impl Work {
    fn add(&mut self, direction: Direction, voice: Voice) {
        if self.is_gone {
            voice.stream.leave();
            return;
        }
        match direction {
            Direction::Playing => self.playing.push(voice),
            Direction::Recording => self.recording.push(voice),
        }
    }
}

/// Opens a card, or the usual one, for playing, recording, both, or only for volumes.
pub fn open(number: Option<usize>, plays: bool, records: bool) -> FsResult<Arc<SoundFile>> {
    let card_for = |direction| {
        let card = match number {
            Some(number) => get(number),
            None => usual(direction),
        };
        card.filter(|card| card.rates[direction as usize].is_some())
            .ok_or(VfsError::NoDevice)
    };
    let stream_for = |is_wanted: bool, direction| -> FsResult<Option<(Arc<Card>, Arc<Stream>)>> {
        if !is_wanted {
            return Ok(None);
        }
        Ok(Some((card_for(direction)?, Arc::new(Stream::new()))))
    };
    let playing = stream_for(plays, Direction::Playing)?;
    let recording = stream_for(records, Direction::Recording)?;
    if !plays && !records {
        usual_or(number).ok_or(VfsError::NoDevice)?;
    }
    let stream = |found: &Option<(Arc<Card>, Arc<Stream>)>| found.as_ref().map(|it| it.1.clone());
    let file = Arc::new(SoundFile {
        number,
        playing: stream(&playing),
        recording: stream(&recording),
    });
    for (direction, found) in [
        (Direction::Playing, playing),
        (Direction::Recording, recording),
    ] {
        if let Some((card, stream)) = found {
            let voice = Voice {
                stream,
                owner: Arc::downgrade(&file),
                resampler: None,
                is_flexible: number.is_none(),
            };
            card.work.lock().add(direction, voice);
        }
    }
    Ok(file)
}

fn usual_or(number: Option<usize>) -> Option<Arc<Card>> {
    match number {
        Some(number) => get(number),
        None => usual(Direction::Playing).or_else(|| usual(Direction::Recording)),
    }
}

impl SoundFile {
    pub fn card(&self) -> FsResult<Arc<Card>> {
        usual_or(self.number).ok_or(VfsError::Gone)
    }

    pub fn streams(&self) -> impl Iterator<Item = &Arc<Stream>> {
        self.playing.iter().chain(&self.recording)
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        self.recording.as_ref().ok_or(VfsError::BadFd)?.read(output)
    }

    pub fn write(&self, input: &[u8]) -> FsResult<usize> {
        self.playing.as_ref().ok_or(VfsError::BadFd)?.write(input)
    }

    pub fn poll(&self) -> PollReady {
        let of = |stream: &Option<Arc<Stream>>, is_playing| {
            let stream = stream.as_ref();
            stream.map_or(PollReady::default(), |stream| stream.poll(is_playing))
        };
        if let Some(stream) = &self.recording
            && !stream.is_running()
            && !stream.is_held()
        {
            // Whoever waits for something to read wants to record.
            stream.run();
        }
        let (playing, recording) = (of(&self.playing, true), of(&self.recording, false));
        PollReady {
            read: recording.read,
            write: playing.write,
            error: playing.error || recording.error,
            hangup: playing.hangup || recording.hangup,
        }
    }

    pub fn add_events(&self, events: &mut Vec<Event>) {
        events.extend(self.streams().map(|stream| stream.event()));
    }
}

impl Drop for SoundFile {
    fn drop(&mut self) {
        if let Some(stream) = &self.playing {
            // The rest is still played, but nobody waits for it. What was stopped stays silent.
            if stream.is_held() {
                stream.reset();
            } else {
                stream.end();
            }
        }
        wake();
    }
}

impl Card {
    pub fn is_chosen(&self) -> bool {
        self.is_chosen.load(Ordering::Relaxed)
    }

    /// Left and right from 0 to `LOUDEST`, and whether the sound is off.
    pub fn volume(&self, direction: Direction) -> ([u8; 2], bool) {
        let value = self.volumes[direction as usize].load(Ordering::Relaxed);
        ([value as u8, (value >> 8) as u8], value & 1 << 16 != 0)
    }

    pub fn set_volume(&self, direction: Direction, sides: [u8; 2], is_off: bool) {
        let [left, right] = sides.map(|side| u32::from(side.min(LOUDEST)));
        let value = left | right << 8 | u32::from(is_off) << 16;
        self.volumes[direction as usize].store(value, Ordering::Relaxed);
    }

    /// Changes the volume of frames. Ears hear steps of the same factor as equal, which the
    /// square comes close to.
    fn factors(&self, direction: Direction) -> [i64; 2] {
        let (sides, is_off) = self.volume(direction);
        let most = i64::from(LOUDEST);
        sides.map(|side| match is_off {
            true => 0,
            false => (i64::from(side) * i64::from(side) << 16) / (most * most),
        })
    }

    /// Plays and records what is due. Returns whether to come back soon.
    fn run(&self) -> bool {
        let mut work = self.work.lock();
        if let Some(player) = &mut work.player {
            player.tend();
        }
        let is_playing = work.play(self.factors(Direction::Playing));
        let is_recording = work.record(self.factors(Direction::Recording));
        is_playing || is_recording
    }
}

impl Work {
    fn play(&mut self, factors: [i64; 2]) -> bool {
        self.playing
            .retain(|voice| voice.owner.strong_count() > 0 || voice.stream.is_running());
        let Some(player) = &mut self.player else {
            return false;
        };
        let (rate, period) = (player.rate(), player.period());
        let target = rate as usize * AHEAD_MS / 1000;
        let mut queued = player.queued();
        let now = uptime_nanos();
        if !self.is_playing || queued != self.stuck.0 {
            self.stuck = (queued, now);
        } else if queued > 0 && now - self.stuck.1 > PATIENCE {
            crate::println!("A sound card does not go on playing.");
            self.playing.iter().for_each(|voice| voice.stream.fail());
            player.stop();
            self.is_playing = false;
            return false;
        }
        let mut is_active = self.playing.iter().any(|voice| voice.stream.is_running());
        while is_active && queued < target {
            let mut sums = alloc::vec![[0i64; 2]; period];
            let delay_ms = (queued + period) as u64 * 1000 / u64::from(rate);
            for voice in &mut self.playing {
                for (sum, frame) in sums.iter_mut().zip(voice.next(rate, period, delay_ms)) {
                    sum[0] += i64::from(frame[0]);
                    sum[1] += i64::from(frame[1]);
                }
            }
            let mix = |sum: &[i64; 2]| -> Frame {
                [0, 1].map(|side| resample::clamp(sum[side] * factors[side] >> 16))
            };
            let frames: Vec<Frame> = sums.iter().map(mix).collect();
            player.play(&frames);
            self.is_playing = true;
            queued += period;
            self.stuck.0 = queued;
            is_active = self.playing.iter().any(|voice| voice.stream.is_running());
        }
        if self.is_playing && !is_active && player.queued() == 0 {
            player.stop();
            self.is_playing = false;
        }
        self.is_playing
    }

    fn record(&mut self, factors: [i64; 2]) -> bool {
        self.recording
            .retain(|voice| voice.owner.strong_count() > 0);
        let is_wanted = self.recording.iter().any(|voice| voice.stream.is_running());
        let Some(recorder) = &mut self.recorder else {
            return false;
        };
        if is_wanted != self.is_recording {
            match is_wanted {
                true => recorder.start(),
                false => recorder.stop(),
            }
            self.is_recording = is_wanted;
            self.silent_since = uptime_nanos();
        }
        let rate = recorder.rate();
        while is_wanted && let Some(mut frames) = recorder.take() {
            self.silent_since = uptime_nanos();
            for frame in &mut frames {
                for (side, factor) in frame.iter_mut().zip(factors) {
                    *side = resample::clamp(i64::from(*side) * factor >> 16);
                }
            }
            for voice in &mut self.recording {
                let resampler = voice.resampler(rate, voice.stream.format().rate);
                resampler.add(frames.iter().copied());
                let count = resampler.available();
                let frames = resampler.take(count);
                voice.stream.add(&frames);
            }
        }
        if is_wanted && uptime_nanos() - self.silent_since > PATIENCE {
            crate::println!("A sound card does not record anything.");
            self.recording.iter().for_each(|voice| voice.stream.fail());
        }
        is_wanted
    }
}

impl Voice {
    fn resampler(&mut self, from: u32, to: u32) -> &mut Resampler {
        if self
            .resampler
            .as_ref()
            .is_none_or(|resampler| resampler.rates() != (from, to))
        {
            self.resampler = None;
        }
        self.resampler
            .get_or_insert_with(|| Resampler::new(from, to))
    }

    /// The next frames at the rate of the card. If the program is late, there is silence.
    fn next(&mut self, rate: u32, count: usize, delay_ms: u64) -> Vec<Frame> {
        let stream = self.stream.clone();
        let from = stream.format().rate;
        let resampler = self.resampler(from, rate);
        let wanted = resampler.wants(count);
        let Some(frames) = stream.take(wanted, delay_ms) else {
            // The next sound does not start with the end of this one.
            self.resampler = None;
            return Vec::new();
        };
        let missing = wanted - frames.len();
        resampler.add(frames);
        resampler.add(core::iter::repeat_n([0; 2], missing));
        resampler.take(count)
    }
}

/// Something to do for the thread for sound. Interrupts may call this.
pub fn wake() {
    sched::notify(Event::Sound);
}

pub fn start() {
    if !sched::start_urgent_server(serve) {
        crate::println!("No memory for the thread that serves sound.");
    }
}

extern "C" fn serve(_: usize) {
    crate::drivers::hda::init();
    loop {
        let changes = sched::changes(Event::Sound);
        let mut is_busy = false;
        follow_the_usual();
        for card in all() {
            is_busy |= card.run();
        }
        let deadline = uptime_nanos() + if is_busy { SHORT } else { LONG };
        let _ = sched::wait_without_signals(&[Event::Sound], Some(deadline), || {
            (sched::changes(Event::Sound) != changes).then_some(())
        });
    }
}

/// Lines for `/proc/devices.txt`: the number, the driver, the rates for playing and recording,
/// and the name.
pub fn list(text: &mut String) {
    use core::fmt::Write;
    let usual = usual(Direction::Playing).map(|card| card.number);
    for card in all() {
        let [playing, recording] = card.rates.map(|rate| rate.unwrap_or(0));
        let state = if usual == Some(card.number) {
            "usual"
        } else {
            ""
        };
        let _ = writeln!(
            text,
            "sound\t{}\t{}\t{playing}\t{recording}\t{state}\t{}",
            card.number, card.driver, card.name
        );
    }
}

pub fn self_test() -> bool {
    resample::self_test() && stream::self_test() && crate::drivers::hda::self_test()
}
