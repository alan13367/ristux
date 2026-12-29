//! Checks `/dev/dsp` and `/dev/mixer`. `sound_check 1` uses the second card and so on. What the
//! cards play is checked from outside, by `scripts/quick_fixture.sh sound`.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use alloc::{format, string::String, vec, vec::Vec};
use ristux_userland::{
    checks::{Checks, millis, print, sleep, status_of},
    installer_support::cstr,
    sys::{self, O_NONBLOCK, O_RDONLY, O_RDWR, O_WRONLY, PollFd},
};

const EPERM: isize = -1;
const EBADF: isize = -9;
const EAGAIN: isize = -11;
const EACCES: isize = -13;
const EFAULT: isize = -14;
const EINVAL: isize = -22;

const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;

const RESET: usize = 0x5000;
const SYNC: usize = 0x5001;
const SPEED: usize = 0xc004_5002;
const STEREO: usize = 0xc004_5003;
const PART_SIZE: usize = 0xc004_5004;
const FORMAT: usize = 0xc004_5005;
const CHANNELS: usize = 0xc004_5006;
const POST: usize = 0x5008;
const PARTS: usize = 0xc004_500a;
const FORMATS: usize = 0x8004_500b;
const OUTPUT_SPACE: usize = 0x8010_500c;
const INPUT_SPACE: usize = 0x8010_500d;
const INPUT_PLACE: usize = 0x800c_5011;
const OUTPUT_PLACE: usize = 0x800c_5012;
const TRIGGER: usize = 0x4004_5010;
const IS_TRIGGERED: usize = 0x8004_5010;
const DELAY: usize = 0x8004_5017;

const MIXER_READ: usize = 0x8004_4d00;
const MIXER_WRITE: usize = 0xc004_4d00;
const MIXER_INFO: usize = 0x805c_4d65;
const VOLUME: usize = 0;
const RECORDING: usize = 11;
const MUTE: usize = 28;
const CHOSEN: usize = 111;
const DEVICES: usize = 0xfe;

const S16: u32 = 0x10;

struct Sound(i32);

impl Sound {
    fn open(path: &str, flags: i32) -> Result<Self, isize> {
        match sys::open(cstr(path.as_bytes()).as_ptr(), flags, 0) {
            fd if fd < 0 => Err(fd),
            fd => Ok(Self(fd as i32)),
        }
    }

    fn call(&self, request: usize) -> isize {
        sys::ioctl(self.0, request, 0)
    }

    /// Sends a number, and gives the one that comes back.
    fn set(&self, request: usize, value: u32) -> isize {
        let mut value = value;
        match sys::ioctl(self.0, request, &raw mut value as usize) {
            0 => value as isize,
            error => error,
        }
    }

    fn get<const N: usize>(&self, request: usize) -> [u32; N] {
        let mut values = [u32::MAX; N];
        let _ = sys::ioctl(self.0, request, values.as_mut_ptr() as usize);
        values
    }

    fn set_format(&self, encoding: u32, channels: u32, rate: u32) -> bool {
        self.set(FORMAT, encoding) == encoding as isize
            && self.set(CHANNELS, channels) == channels as isize
            && self.set(SPEED, rate) == rate as isize
    }

    fn write(&self, data: &[u8]) -> isize {
        sys::write(self.0, data)
    }

    fn poll(&self, events: i16, timeout: i32) -> i16 {
        let mut entry = PollFd {
            fd: self.0,
            events,
            revents: 0,
        };
        let _ = sys::poll(&mut entry, 1, timeout);
        entry.revents
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        let _ = sys::close(self.0);
    }
}

fn check_format(checks: &mut Checks, dsp: &str) {
    let Ok(sound) = Sound::open(dsp, O_WRONLY) else {
        checks.that("open for playing", false);
        return;
    };
    checks.is("8 bits at first", sound.set(FORMAT, 0), 8);
    checks.is("one channel at first", sound.set(CHANNELS, 0), 1);
    checks.is("8000 Hz at first", sound.set(SPEED, 0), 8000);
    let [formats] = sound.get(FORMATS);
    checks.that("the formats", formats & 0x18 == 0x18);
    checks.is("16 bits", sound.set(FORMAT, S16), 16);
    checks.is("an unknown format", sound.set(FORMAT, 0x4000_0000), 16);
    checks.is("two channels", sound.set(STEREO, 1), 1);
    checks.is("are two", sound.set(CHANNELS, 0), 2);
    checks.is("too many channels", sound.set(CHANNELS, 100), 8);
    checks.is("44100 Hz", sound.set(SPEED, 44_100), 44_100);
    checks.is("too slow", sound.set(SPEED, 1), 4000);
    checks.is("too fast", sound.set(SPEED, 1 << 30), 192_000);
    checks.is("an unknown request", sound.set(0xc004_50ff, 0), EINVAL);
    checks.is("a bad address", sys::ioctl(sound.0, SPEED, 8), EFAULT);
    checks.is(
        "recording is not possible",
        sound.set(INPUT_SPACE, 0),
        EINVAL,
    );
    checks.is("reading", sys::read(sound.0, &mut [0; 8]), EBADF);
    // Four parts of 1024 bytes
    checks.is(
        "choose the room",
        sound.set(PARTS, 4 << 16 | 10),
        4 << 16 | 10,
    );
    checks.is("the size of parts", sound.set(PART_SIZE, 0), 1024);
    let space = sound.get::<4>(OUTPUT_SPACE);
    checks.that(&format!("the room {space:?}"), space == [4, 4, 1024, 4096]);
    checks.is("huge parts", sound.set(PARTS, 0x7fff_7fff), 0x7fff_7fff);
    let [_, count, size, bytes] = sound.get::<4>(OUTPUT_SPACE);
    checks.that("have a limit", bytes == count * size && bytes <= 1 << 20);
}

fn check_playing(checks: &mut Checks, dsp: &str) {
    let Ok(sound) = Sound::open(dsp, O_WRONLY | O_NONBLOCK) else {
        return;
    };
    checks.that("a format", sound.set_format(S16, 2, 48_000));
    let [_, _, part, room] = sound.get::<4>(OUTPUT_SPACE);
    checks.that("room for some time", (9600..200_000).contains(&room));
    checks.is("there is room", sound.poll(POLLOUT, 0).into(), 4);
    let silence = vec![0; room as usize];
    // Less than half does not start anything.
    checks.is(
        "write a little",
        sound.write(&silence[..part as usize]),
        part as isize,
    );
    sleep(60);
    let [played, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.is("it waits for more", played as isize, 0);
    checks.is("start it", sound.call(POST), 0);
    sleep(150);
    let [played, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.is("it is played", played as isize, part as isize);

    checks.is("forget everything", sound.call(RESET), 0);
    let first = sound.write(&silence);
    checks.is("fill the room", first, room as isize);
    let mut total = first;
    while let count @ 1.. = sound.write(&silence) {
        total += count;
    }
    // A piece can end just now.
    let last = match sound.write(&silence) {
        count @ 1.. => {
            total += count;
            sound.write(&silence)
        }
        result => result,
    };
    checks.is("it is full", last, EAGAIN);
    checks.is("poll says so", sound.poll(POLLOUT, 0).into(), 0);
    let start = millis();
    checks.is("until there is room", sound.poll(POLLOUT, 2000).into(), 4);
    checks.that("which is soon", millis() - start < 200);
    let [delay] = sound.get(DELAY);
    checks.that(
        &format!("{delay} bytes are to be heard"),
        delay > part && delay < room + 48_000,
    );
    checks.is("wait for the end", sound.call(SYNC), 0);
    let [played, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.is("all was played", played as isize, total);
    let [delay] = sound.get(DELAY);
    checks.is("nothing is left", delay as isize, 0);
    checks.is("an end without a sound", sound.call(SYNC), 0);

    checks.is("forget it", sound.call(RESET), 0);
    checks.is("stop it before the start", sound.set(TRIGGER, 0), 0);
    let count = sound.write(&silence);
    sleep(60);
    let [played, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.is("it does not start by itself", played as isize, 0);
    checks.is("start both directions", sound.set(TRIGGER, 3), EINVAL);
    checks.is("start it", sound.set(TRIGGER, 2), 2);
    checks.is("it says so", sound.get::<1>(IS_TRIGGERED)[0] as isize, 2);
    sleep(60);
    checks.is("stop it", sound.set(TRIGGER, 0), 0);
    let [before, ..] = sound.get::<3>(OUTPUT_PLACE);
    sleep(60);
    let [after, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.that("a part was played", before > 0 && (before as isize) < count);
    checks.is("it stays where it is", after as isize, before as isize);
    checks.is("go on", sound.set(TRIGGER, 2), 2);
    checks.is("until the end", sound.call(SYNC), 0);
    let [played, ..] = sound.get::<3>(OUTPUT_PLACE);
    checks.is("nothing was lost", played as isize, count);
}

fn check_time(checks: &mut Checks, dsp: &str) {
    let Ok(sound) = Sound::open(dsp, O_WRONLY) else {
        return;
    };
    // Half a second in a format that has to be changed
    checks.that("a rare format", sound.set_format(0x4_0000, 3, 22_050));
    let start = millis();
    let data = vec![0; 22_050 / 2 * 9];
    checks.is("half a second", sound.write(&data), data.len() as isize);
    checks.is("until its end", sound.call(SYNC), 0);
    checks.takes("it takes", millis() - start, 520);

    let start = millis();
    let count = sound.write(&data[..22_050]);
    let other = Sound::open(dsp, O_WRONLY);
    checks.that("two at the same time", count == 22_050 && other.is_ok());
    drop(sound);
    checks.that("closing does not wait", millis() - start < 100);
}

fn check_recording(checks: &mut Checks, dsp: &str) {
    let Ok(sound) = Sound::open(dsp, O_RDWR) else {
        checks.that("open for recording", false);
        return;
    };
    checks.that("a format", sound.set_format(S16, 2, 44_100));
    checks.is("less than a frame", sys::read(sound.0, &mut [0; 3]), EINVAL);
    checks.is("wait for sound", sound.poll(POLLIN, 1000).into(), 1);
    let [parts, _, part, bytes] = sound.get::<4>(INPUT_SPACE);
    checks.that("there is some", parts >= 1 && bytes >= part);
    let start = millis();
    let mut buffer = vec![0xaa; 44_100 * 4 / 2];
    let mut len = 0;
    while len < buffer.len() {
        match sys::read(sound.0, &mut buffer[len..]) {
            count @ 1.. => len += count as usize,
            _ => break,
        }
    }
    checks.is("read half a second", len as isize, buffer.len() as isize);
    let took = millis() - start;
    checks.that(&format!("in {took} ms"), (350..600).contains(&took));
    checks.is("whole frames", sys::read(sound.0, &mut buffer[..7]), 4);
    let [recorded, ..] = sound.get::<3>(INPUT_PLACE);
    checks.that("they are counted", recorded as usize >= len);
    checks.is("play at the same time", sound.write(&buffer[..4096]), 4096);
}

fn check_mixer(checks: &mut Checks, mixer: &str) {
    let Ok(sound) = Sound::open(mixer, O_RDONLY) else {
        checks.that("open the mixer", false);
        return;
    };
    let volume = |number: usize| sound.set(MIXER_READ | number, 0);
    let change = |number: usize, value: u32| sound.set(MIXER_WRITE | number, value);
    let devices = volume(DEVICES);
    checks.that("there is a volume", devices & 1 << VOLUME != 0);
    let old = volume(VOLUME);
    checks.is("set both sides", change(VOLUME, 20 << 8 | 90), 20 << 8 | 90);
    checks.is("they stay", volume(VOLUME), 20 << 8 | 90);
    checks.is("too loud", change(VOLUME, 0xff_ffff), 100 << 8 | 100);
    checks.is("turn it off", change(MUTE, 1), 1);
    checks.is("the volume stays", volume(VOLUME), 100 << 8 | 100);
    checks.is("turn it on", change(MUTE, 0), 0);
    let _ = change(VOLUME, old as u32);
    if devices & 1 << RECORDING != 0 {
        let old = volume(RECORDING);
        checks.is("recording", change(RECORDING, 30 << 8 | 30), 30 << 8 | 30);
        checks.that("is another volume", volume(VOLUME) != 30 << 8 | 30);
        let _ = change(RECORDING, old as u32);
    }
    checks.is("a volume that is missing", volume(7), EINVAL);
    checks.is("set it", change(7, 50), EPERM);
    checks.is("no sound in the mixer", sound.set(SPEED, 0), -25);
    checks.is("a bad address", sys::ioctl(sound.0, MIXER_READ, 8), EFAULT);
    let mut info = [0u8; 0x5c];
    let result = sys::ioctl(sound.0, MIXER_INFO, info.as_mut_ptr() as usize);
    checks.that("the name", result == 0 && info[0] != 0 && info[16] != 0);
}

/// Somebody chooses the card for all programs, also while one plays.
fn check_choice(checks: &mut Checks) {
    let name = |path: &str| {
        let mut info = [0u8; 0x5c];
        let sound = Sound::open(path, O_RDONLY).ok()?;
        let result = sys::ioctl(sound.0, MIXER_INFO, info.as_mut_ptr() as usize);
        (result == 0).then_some(info)
    };
    let cards = (0..4).map(|number| format!("/dev/mixer{number}"));
    let cards: Vec<_> = cards
        .filter_map(|path| Some((Sound::open(&path, O_RDONLY).ok()?, name(&path)?)))
        .collect();
    let best = name("/dev/mixer");
    let Some((other, its_name)) = cards.iter().find(|card| Some(card.1) != best) else {
        return;
    };
    let is_chosen = |sound: &Sound| sound.set(MIXER_READ | CHOSEN, 0);
    let choose = |sound: &Sound, value: u32| sound.set(MIXER_WRITE | CHOSEN, value);
    checks.that("nobody has chosen", cards.iter().all(|card| is_chosen(&card.0) == 0));

    let playing = Sound::open("/dev/dsp", O_WRONLY);
    let Ok(playing) = playing.inspect(|it| _ = it.set_format(S16, 2, 48_000)) else {
        checks.that("play somewhere", false);
        return;
    };
    let start = millis();
    let data = vec![0; 48_000 * 4 / 5];
    checks.is("play", playing.write(&data), data.len() as isize);
    let _ = playing.call(POST);
    sleep(60);
    checks.is("choose another card", choose(other, 1), 1);
    checks.that("it is the usual one", name("/dev/mixer").as_ref() == Some(its_name));
    sleep(60);
    let is_other = |card: &&(Sound, [u8; 0x5c])| card.1 != *its_name;
    for (sound, _) in cards.iter().filter(is_other) {
        checks.is("only one is chosen", is_chosen(sound), 0);
        checks.is("not to choose one", choose(sound, 0), 0);
    }
    checks.is("changes no other", is_chosen(other), 1);
    checks.is("what plays goes on there", playing.call(SYNC), 0);
    let took = millis() - start;
    checks.that(&format!("until its end, in {took} ms"), (150..500).contains(&took));
    checks.is("forget it", choose(other, 0), 0);
    checks.that("the best is used again", name("/dev/mixer") == best);
    let request = MIXER_WRITE | CHOSEN;
    checks.is("a bad address", sys::ioctl(other.0, request, 8), EFAULT);
}

fn check_owners(checks: &mut Checks, dsp: &str) {
    let open_as = |groups: &[u32]| {
        status_of(|| {
            let is_changed =
                sys::setgroups(groups) >= 0 && sys::setgid(1234) >= 0 && sys::setuid(1234) >= 0;
            match Sound::open(dsp, O_WRONLY) {
                _ if !is_changed => 9,
                Err(EACCES) => 1,
                Err(_) => 2,
                Ok(_) => 0,
            }
        })
    };
    checks.is("somebody else", open_as(&[]) as isize, 1 << 8);
    checks.is("the group audio", open_as(&[29]) as isize, 0);
}

fn main(args: &[&[u8]]) -> i32 {
    let is_verbose = args.last() == Some(&b"verbose".as_slice());
    let number = match args.get(1).copied() {
        Some(number) if number.iter().all(u8::is_ascii_digit) => String::from_utf8_lossy(number),
        None | Some(b"verbose") => "".into(),
        Some(_) => {
            print("usage: sound_check [CARD] [verbose]\n");
            return 2;
        }
    };
    let (dsp, mixer) = (format!("/dev/dsp{number}"), format!("/dev/mixer{number}"));
    let checks = &mut Checks::new("sound_check", is_verbose);
    check_format(checks, &dsp);
    check_playing(checks, &dsp);
    check_time(checks, &dsp);
    check_recording(checks, &dsp);
    check_mixer(checks, &mixer);
    check_choice(checks);
    check_owners(checks, &dsp);
    checks.finish()
}

ristux_userland::program_main!(main);
