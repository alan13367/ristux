//! `aplay`, `arecord`, `amixer`, and `speaker-test`: sound as with the tools of ALSA.

use std::{
    f64::consts::TAU,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    sync::atomic::{AtomicI32, Ordering},
};

use ristux_programs::{
    args::{self, Found, Known},
    describe, path,
};

use crate::{Outcome, shown};

const RESET: u32 = 0x5000;
const SYNC: u32 = 0x5001;
const SPEED: u32 = 0xc004_5002;
const FORMAT: u32 = 0xc004_5005;
const CHANNELS: u32 = 0xc004_5006;
const OUTPUT_ROOM: u32 = 0x8010_500c;

const READ_MIXER: u32 = 0x8004_4d00;
const WRITE_MIXER: u32 = 0xc004_4d00;
const MIXER_VOLUMES: u32 = 0xfe;
const VOLUME: u32 = 0;
const RECORDING: u32 = 11;
const MUTE: u32 = 28;

fn ask<T>(file: &File, request: u32, value: &mut T) -> io::Result<()> {
    // SAFETY: the kernel only writes what belongs to the request, which fits into the value.
    match unsafe { libc::ioctl(file.as_raw_fd(), request as _, value as *mut T) } {
        0.. => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

struct Card {
    number: usize,
    driver: String,
    plays: bool,
    records: bool,
    name: String,
}

impl Card {
    fn all() -> Vec<Self> {
        let text = fs::read_to_string("/proc/devices.txt").unwrap_or_default();
        let mut cards: Vec<_> = text.lines().filter_map(Self::parse).collect();
        cards.sort_by_key(|card| card.number);
        cards
    }

    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split('\t').collect();
        let ["sound", number, driver, playing, recording, _, name] = fields[..] else {
            return None;
        };
        Some(Self {
            number: number.parse().ok()?,
            driver: driver.into(),
            plays: playing != "0",
            records: recording != "0",
            name: name.into(),
        })
    }

    /// A short name, as ALSA makes them.
    fn id(&self) -> String {
        let letters = self.name.chars().filter(char::is_ascii_alphanumeric);
        letters.take(15).collect()
    }
}

/// What a name such as `hw:1,0` stands for.
enum Target {
    Usual,
    Card(usize),
    /// Takes everything, and gives silence.
    Nothing,
}

impl Target {
    fn parse(name: &str) -> Option<Self> {
        let (kind, rest) = name.split_once(':').unwrap_or((name, ""));
        match kind {
            "null" => return Some(Self::Nothing),
            "default" | "sysdefault" | "hw" | "plughw" | "front" | "dmix" | "dsnoop" => {}
            _ => return None,
        }
        let card = rest.split(',').next().unwrap_or_default();
        let card = card.strip_prefix("CARD=").unwrap_or(card);
        if card.is_empty() {
            return Some(Self::Usual);
        }
        let mut cards = Card::all().into_iter();
        let found = cards.find(|it| it.id() == card || it.number.to_string() == card)?;
        Some(Self::Card(found.number))
    }

    fn path(&self, kind: &str) -> String {
        match self {
            Self::Nothing => "/dev/null".into(),
            Self::Usual => format!("/dev/{kind}"),
            Self::Card(number) => format!("/dev/{kind}{number}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Encoding {
    name: &'static str,
    text: &'static str,
    /// The number of OSS, or that of the one it is changed to.
    number: i32,
    size: usize,
    bits: u16,
}

const fn encoding(
    name: &'static str,
    text: &'static str,
    number: i32,
    size: usize,
    bits: u16,
) -> Encoding {
    Encoding {
        name,
        text,
        number,
        size,
        bits,
    }
}

const U8: Encoding = encoding("U8", "Unsigned 8 bit", 0x8, 1, 8);
const S16: Encoding = encoding("S16_LE", "Signed 16 bit Little Endian", 0x10, 2, 16);
const S16_BIG: Encoding = encoding("S16_BE", "Signed 16 bit Big Endian", 0x20, 2, 16);
const FLOAT: Encoding = encoding("FLOAT_LE", "Float 32 bit Little Endian", 0x1000, 4, 32);
const ENCODINGS: [Encoding; 9] = [
    encoding("S8", "Signed 8 bit", 0x40, 1, 8),
    U8,
    S16,
    S16_BIG,
    encoding("U16_LE", "Unsigned 16 bit Little Endian", 0x80, 2, 16),
    encoding("S24_LE", "Signed 24 bit Little Endian", 0x8000, 4, 24),
    encoding("S32_LE", "Signed 32 bit Little Endian", 0x1000, 4, 32),
    FLOAT,
    encoding(
        "S24_3LE",
        "Signed 24 bit Little Endian in 3bytes",
        0x4_0000,
        3,
        24,
    ),
];

#[derive(Clone, Copy, PartialEq)]
struct Format {
    encoding: Encoding,
    rate: u32,
    channels: usize,
}

impl Format {
    fn frame_size(&self) -> usize {
        self.encoding.size * self.channels
    }

    fn describe(&self) -> String {
        let channels = match self.channels {
            1 => "Mono".into(),
            2 => "Stereo".into(),
            count => format!("Channels {count}"),
        };
        format!("{}, Rate {} Hz, {channels}", self.encoding.text, self.rate)
    }

    /// Tells the kernel, which changes everything into what the card needs.
    fn apply(&self, sound: &File) -> io::Result<()> {
        for (request, wanted) in [
            (FORMAT, self.encoding.number),
            (CHANNELS, self.channels as i32),
            (SPEED, self.rate as i32),
        ] {
            let mut value = wanted;
            ask(sound, request, &mut value)?;
            if value != wanted {
                let message = "the sound card does not support this format";
                return Err(io::Error::other(message));
            }
        }
        Ok(())
    }

    /// Changes numbers that the kernel does not know.
    fn convert(&self, data: &mut [u8]) {
        if self.encoding != FLOAT {
            return;
        }
        for bytes in data.chunks_exact_mut(4) {
            let value = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // This conversion keeps to the limits.
            let value = (f64::from(value) * f64::from(i32::MAX)) as i32;
            bytes.copy_from_slice(&value.to_le_bytes());
        }
    }
}

/// The signal that asked the program to end.
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn remember(signal: i32) {
    SIGNAL.store(signal, Ordering::Relaxed);
}

/// Signals end what waits, so that a recording gets its length.
fn watch_signals() {
    // SAFETY: the handler only stores a number.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = remember as extern "C" fn(i32) as libc::sighandler_t;
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut());
    }
}

fn was_stopped() -> bool {
    SIGNAL.load(Ordering::Relaxed) != 0
}

const PLAY: Known = Known {
    short: "hlLD:qt:c:f:r:d:s:MNF:B:A:R:T:vV:ICPi\u{1}\u{2}",
    long: &[
        ("help", '\u{1}'),
        ("version", '\u{2}'),
        ("list-devices", 'l'),
        ("list-pcms", 'L'),
        ("device", 'D'),
        ("quiet", 'q'),
        ("file-type", 't'),
        ("channels", 'c'),
        ("format", 'f'),
        ("rate", 'r'),
        ("duration", 'd'),
        ("samples", 's'),
        ("mmap", 'M'),
        ("nonblock", 'N'),
        ("period-time", 'F'),
        ("buffer-time", 'B'),
        ("avail-min", 'A'),
        ("start-delay", 'R'),
        ("stop-delay", 'T'),
        ("verbose", 'v'),
        ("vumeter", 'V'),
    ],
    stops_early: false,
};

fn play_help(name: &str) -> String {
    let names: Vec<_> = ENCODINGS.iter().map(|it| it.name).collect();
    format!(
        "\
Usage: {name} [OPTION]... [FILE]...

-h, --help              help
    --version           print current version
-l, --list-devices      list all soundcards and digital audio devices
-L, --list-pcms         list device names
-D, --device=NAME       select PCM by name
-q, --quiet             quiet mode
-t, --file-type TYPE    file type (wav or raw)
-c, --channels=#        channels
-f, --format=FORMAT     sample format (case insensitive)
-r, --rate=#            sample rate
-d, --duration=#        interrupt after # seconds
-s, --samples=#         interrupt after # samples per channel
Recognized sample formats are: {}
The available format shortcuts are:
-f cd (16 bit little endian, 44100, stereo)
-f cdr (16 bit big endian, 44100, stereo)
-f dat (16 bit little endian, 48000, stereo)
",
        names.join(" ")
    )
}

/// The options of these commands, which answer mistakes in their own way.
fn read_options(known: &Known, name: &str, help: &str) -> Result<Option<Found>, (u8, String)> {
    let found = known.parse(args::all()).map_err(|err| {
        eprintln!("{name}: {err}\nTry `{name} --help' for more information.");
        (1, String::new())
    })?;
    let has = |wanted: &[char]| found.options.iter().any(|(it, _)| wanted.contains(it));
    if has(&['h', '\u{1}']) {
        print!("{help}");
        return Ok(None);
    }
    if has(&['\u{2}']) {
        println!("{name}: version {} (ristux)", env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    Ok(Some(found))
}

struct Request {
    device: String,
    is_quiet: bool,
    is_raw: bool,
    format: Format,
    has_format: bool,
    seconds: u64,
    samples: u64,
    files: Vec<Vec<u8>>,
}

impl Request {
    /// How many bytes to move at most.
    fn limit(&self, format: &Format) -> u64 {
        let frames = match (self.seconds, self.samples) {
            (0, 0) => return u64::MAX,
            (0, samples) => samples,
            (seconds, _) => seconds.saturating_mul(format.rate.into()),
        };
        frames.saturating_mul(format.frame_size() as u64)
    }
}

pub fn aplay() -> Outcome {
    play_or_record("aplay", false)
}

pub fn arecord() -> Outcome {
    play_or_record("arecord", true)
}

fn play_or_record(name: &str, records: bool) -> Outcome {
    let Some(found) = read_options(&PLAY, name, &play_help(name))? else {
        return Ok(0);
    };
    let mut request = Request {
        device: "default".into(),
        is_quiet: false,
        is_raw: false,
        format: Format {
            encoding: U8,
            rate: 8000,
            channels: 1,
        },
        has_format: false,
        seconds: 0,
        samples: 0,
        files: found.rest,
    };
    for (letter, value) in &found.options {
        let text = shown(value.as_deref().unwrap_or_default());
        let number = || {
            let wrong = || (1, format!("invalid number '{text}'"));
            text.parse::<u64>().map_err(|_| wrong())
        };
        match letter {
            'l' => return list_cards(name, records),
            'L' => return list_names(records),
            'D' => request.device = text,
            'q' => request.is_quiet = true,
            't' => {
                request.is_raw = match text.to_ascii_lowercase().as_str() {
                    "wav" => false,
                    "raw" => true,
                    _ => return Err((1, format!("unrecognized file format {text}"))),
                }
            }
            'c' => {
                request.format.channels = match number()? {
                    count @ 1..=8 => count as usize,
                    _ => return Err((1, format!("value {text} for channels is invalid"))),
                }
            }
            'f' => {
                request.has_format = true;
                let format = &mut request.format;
                let shortcut = match text.to_ascii_lowercase().as_str() {
                    "cd" => Some((S16, 44_100)),
                    "cdr" => Some((S16_BIG, 44_100)),
                    "dat" => Some((S16, 48_000)),
                    _ => None,
                };
                if let Some((encoding, rate)) = shortcut {
                    (format.encoding, format.rate, format.channels) = (encoding, rate, 2);
                    continue;
                }
                let mut known = ENCODINGS.iter();
                let found = known.find(|it| it.name.eq_ignore_ascii_case(&text));
                format.encoding =
                    *found.ok_or_else(|| (1, format!("wrong extended format '{text}'")))?;
            }
            'r' => {
                let rate = match number()? {
                    // In kHz.
                    small @ ..1000 => small * 1000,
                    rate => rate,
                };
                if !(4000..=192_000).contains(&rate) {
                    return Err((1, format!("bad speed value {rate}")));
                }
                request.format.rate = rate as u32;
            }
            'd' => request.seconds = number()?,
            's' => request.samples = number()?,
            _ => {}
        }
    }
    let target = Target::parse(&request.device);
    let open = |target: Target| {
        let mut options = OpenOptions::new();
        match records {
            true if matches!(target, Target::Nothing) => File::open("/dev/zero"),
            true => options.read(true).open(target.path("dsp")),
            false => options.write(true).open(target.path("dsp")),
        }
    };
    let is_real = !matches!(target, Some(Target::Nothing));
    let missing = || io::Error::from_raw_os_error(libc::ENOENT);
    let sound = target.ok_or_else(missing).and_then(open);
    let sound = sound.map_err(|err| (1, format!("audio open error: {}", describe(&err))))?;
    watch_signals();
    let result = match records {
        true => record(&sound, is_real, &request),
        false => play_all(&sound, is_real, &request),
    };
    if was_stopped() {
        let name = match SIGNAL.load(Ordering::Relaxed) {
            libc::SIGINT => "Interrupt",
            _ => "Terminated",
        };
        if !request.is_quiet {
            eprintln!("Aborted by signal {name}...");
        }
        return Ok(1);
    }
    result
}

fn list_cards(name: &str, records: bool) -> Outcome {
    let cards = Card::all();
    if cards.is_empty() {
        eprintln!("{name}: no soundcards found...");
        return Ok(0);
    }
    let kind = if records { "CAPTURE" } else { "PLAYBACK" };
    println!("**** List of {kind} Hardware Devices ****");
    for card in cards {
        if if records { card.records } else { card.plays } {
            println!(
                "card {}: {} [{}], device 0: {} [{}]\n  Subdevices: 1/1\n  \
                 Subdevice #0: subdevice #0",
                card.number,
                card.id(),
                card.name,
                card.driver,
                card.driver
            );
        }
    }
    Ok(0)
}

fn list_names(records: bool) -> Outcome {
    println!("null\n    Discard all samples (playback) or generate zero samples (capture)");
    println!("default\n    Default Audio Device");
    for card in Card::all() {
        if if records { card.records } else { card.plays } {
            println!("hw:CARD={},DEV=0\n    {}", card.id(), card.name);
        }
    }
    Ok(0)
}

fn play_all(sound: &File, is_real: bool, request: &Request) -> Outcome {
    let mut status = 0;
    let stdin = [b"-".to_vec()];
    let files = match request.files.is_empty() {
        true => &stdin[..],
        false => &request.files,
    };
    for name in files {
        if was_stopped() {
            break;
        }
        let (name, mut input): (String, Box<dyn Read>) = if name == b"-" {
            ("stdin".into(), Box::new(io::stdin().lock()))
        } else {
            match File::open(path(name)) {
                Ok(file) => (shown(name), Box::new(file)),
                Err(err) => {
                    eprintln!("{}: {}", shown(name), describe(&err));
                    status = 1;
                    continue;
                }
            }
        };
        play(sound, is_real, request, &name, &mut input)?;
    }
    Ok(status)
}

fn play(
    sound: &File,
    is_real: bool,
    request: &Request,
    name: &str,
    input: &mut dyn Read,
) -> Result<(), (u8, String)> {
    let failed = |err: io::Error| (1, format!("read error: {}", describe(&err)));
    let mut format = request.format;
    let mut start = Vec::new();
    let mut left = u64::MAX;
    let mut kind = "raw data";
    if !request.is_raw {
        input.take(12).read_to_end(&mut start).map_err(failed)?;
        if start.is_empty() {
            return Err((1, "read error".into()));
        }
        if start.starts_with(b"RIFF") && start.ends_with(b"WAVE") {
            (format, left) = read_header(input).map_err(|message| (1, message))?;
            start.clear();
            kind = "WAVE";
            if request.has_format && request.format.encoding != format.encoding {
                eprintln!("Warning: format is changed to {}", format.encoding.name);
            }
        }
    }
    if !request.is_quiet {
        eprintln!("Playing {kind} '{name}' : {}", format.describe());
    }
    let unusable = |err: io::Error| (1, format!("cannot set the format: {}", describe(&err)));
    if is_real {
        format.apply(sound).map_err(unusable)?;
    }
    let mut input = start
        .as_slice()
        .chain(input)
        .take(left.min(request.limit(&format)));
    // About a tenth of a second, so that a signal is noticed soon.
    let frames = (format.rate as usize / 10).max(1);
    let mut buffer = vec![0; frames * format.frame_size()];
    loop {
        let mut len = 0;
        while len < buffer.len() && !was_stopped() {
            match input.read(&mut buffer[len..]) {
                Ok(0) => break,
                Ok(count) => len += count,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(failed(err)),
            }
        }
        if was_stopped() {
            let _ = ask(sound, RESET, &mut 0);
            return Ok(());
        }
        if len == 0 {
            break;
        }
        format.convert(&mut buffer[..len]);
        write_sound(sound, &buffer[..len])
            .map_err(|err| (1, format!("write error: {}", describe(&err))))?;
    }
    while is_real && !was_stopped() {
        match ask(sound, SYNC, &mut 0) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            _ => break,
        }
    }
    if was_stopped() {
        let _ = ask(sound, RESET, &mut 0);
    }
    Ok(())
}

/// Writes everything, unless a signal asks to end.
fn write_sound(mut sound: &File, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() && !was_stopped() {
        match sound.write(data) {
            Ok(count) => data = &data[count..],
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Reads up to the data of a WAVE file, and gives its format and length.
fn read_header(input: &mut dyn Read) -> Result<(Format, u64), String> {
    let mut format = None;
    loop {
        let mut head = [0; 8];
        let error = |_| String::from("can't find the data of this WAVE file");
        input.read_exact(&mut head).map_err(error)?;
        let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        if &head[..4] == b"data" {
            let format = format.ok_or("this WAVE file does not say its format")?;
            // Files that were written into a pipe do not know their length.
            let is_known = !matches!(len, 0 | 0x7fff_0000..);
            return Ok((format, if is_known { len.into() } else { u64::MAX }));
        }
        // Parts begin at even places.
        let len = u64::from(len).next_multiple_of(2);
        if &head[..4] != b"fmt " {
            io::copy(&mut input.take(len), &mut io::sink()).map_err(error)?;
            continue;
        }
        let mut part = Vec::new();
        input.take(len).read_to_end(&mut part).map_err(error)?;
        format = Some(parse_format(&part)?);
    }
}

fn parse_format(part: &[u8]) -> Result<Format, String> {
    const PCM: u16 = 1;
    const IEEE_FLOAT: u16 = 3;
    const EXTENSIBLE: u16 = 0xfffe;
    let short = |at: usize| {
        let bytes = part.get(at..at + 2).ok_or("the WAVE file is broken")?;
        Ok::<_, String>(u16::from_le_bytes([bytes[0], bytes[1]]))
    };
    let kind = match short(0)? {
        EXTENSIBLE => short(24)?,
        kind => kind,
    };
    let channels = usize::from(short(2)?);
    let rate = u32::from(short(4)?) | u32::from(short(6)?) << 16;
    let bits = short(14)?;
    if !(1..=8).contains(&channels) || !(4000..=192_000).contains(&rate) {
        return Err(format!("can't play {channels} channels at {rate} Hz"));
    }
    let size = usize::from(short(12)?) / channels;
    let name = match (kind, size, bits) {
        (PCM, 1, _) => "U8",
        (PCM, 2, _) => "S16_LE",
        (PCM, 3, _) => "S24_3LE",
        (PCM, 4, 24) => "S24_LE",
        (PCM, 4, _) => "S32_LE",
        (IEEE_FLOAT, 4, _) => "FLOAT_LE",
        (PCM | IEEE_FLOAT, ..) => {
            return Err(format!(
                "can't play WAVE files with samples {bits} bits wide"
            ));
        }
        _ => return Err(format!("can't play WAVE-file format 0x{kind:04x}")),
    };
    let mut known = ENCODINGS.iter();
    let encoding = known.find(|it| it.name == name).ok_or("unknown format")?;
    Ok(Format {
        encoding: *encoding,
        rate,
        channels,
    })
}

fn header(format: &Format, len: u32) -> Vec<u8> {
    let frame = format.frame_size();
    let kind: u16 = if format.encoding == FLOAT { 3 } else { 1 };
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(len.saturating_add(36).to_le_bytes());
    bytes.extend(b"WAVEfmt \x10\0\0\0");
    bytes.extend(kind.to_le_bytes());
    bytes.extend((format.channels as u16).to_le_bytes());
    bytes.extend(format.rate.to_le_bytes());
    bytes.extend((format.rate * frame as u32).to_le_bytes());
    bytes.extend((frame as u16).to_le_bytes());
    let bits = match format.encoding.size {
        4 => 32,
        _ => format.encoding.bits,
    };
    bytes.extend(u16::to_le_bytes(bits));
    bytes.extend(b"data");
    bytes.extend(len.to_le_bytes());
    bytes
}

fn record(mut sound: &File, is_real: bool, request: &Request) -> Outcome {
    let format = request.format;
    if format.encoding == FLOAT || format.encoding == S16_BIG && !request.is_raw {
        let message = "can't record this format, try S16_LE or S32_LE";
        return Err((1, message.into()));
    }
    let name = request.files.first().filter(|name| *name != b"-");
    let kind = if request.is_raw { "raw data" } else { "WAVE" };
    if !request.is_quiet {
        let name = name.map_or("stdin".into(), |name| shown(name));
        eprintln!("Recording {kind} '{name}' : {}", format.describe());
    }
    let failed = |err: io::Error| (1, format!("write error: {}", describe(&err)));
    let mut file = match name {
        Some(name) => Some(File::create(path(name)).map_err(|err| {
            let message = format!("{}: {}", shown(name), describe(&err));
            (1, message)
        })?),
        None => None,
    };
    let mut stdout = io::stdout().lock();
    let mut put = |file: &mut Option<File>, bytes: &[u8]| match file {
        Some(file) => file.write_all(bytes),
        None => stdout.write_all(bytes).and_then(|()| stdout.flush()),
    };
    let limit = request.limit(&format);
    if !request.is_raw {
        let most = 0x7fff_ffff / format.frame_size() * format.frame_size();
        let len = limit.min(most as u64) as u32;
        put(&mut file, &header(&format, len)).map_err(failed)?;
    }
    if is_real {
        let unusable = |err: io::Error| (1, format!("cannot set the format: {}", describe(&err)));
        format.apply(sound).map_err(unusable)?;
    }
    let mut buffer = vec![0; 1024 * format.frame_size()];
    let mut done = 0;
    let mut result = Ok(0);
    while done < limit && !was_stopped() {
        let wanted = (limit - done).min(buffer.len() as u64) as usize;
        match sound.read(&mut buffer[..wanted]) {
            Ok(count) => {
                put(&mut file, &buffer[..count]).map_err(failed)?;
                done += count as u64;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                result = Err((1, format!("read error: {}", describe(&err))));
                break;
            }
        }
    }
    if let Some(file) = &mut file
        && !request.is_raw
        && done != limit
    {
        // Now the length is known.
        let len = u32::try_from(done).unwrap_or(u32::MAX);
        file.seek(SeekFrom::Start(0)).map_err(failed)?;
        file.write_all(&header(&format, len)).map_err(failed)?;
    }
    result
}

const SPEAKER_TEST: Known = Known {
    short: "hD:r:c:f:F:b:p:P:t:l:s:w:W:XS:\u{1}\u{2}",
    long: &[
        ("help", '\u{1}'),
        ("version", '\u{2}'),
        ("device", 'D'),
        ("rate", 'r'),
        ("channels", 'c'),
        ("frequency", 'f'),
        ("format", 'F'),
        ("buffer", 'b'),
        ("period", 'p'),
        ("nperiods", 'P'),
        ("test", 't'),
        ("nloops", 'l'),
        ("speaker", 's'),
        ("force-frequency", 'X'),
        ("scale", 'S'),
    ],
    stops_early: false,
};

const SPEAKER_TEST_HELP: &str = "\
Usage: speaker-test [OPTION]...
-h,--help	help
-D,--device	playback device
-r,--rate	stream rate in Hz
-c,--channels	count of channels in stream
-f,--frequency	sine wave frequency in Hz
-t,--test	pink=use pink noise, sine=use sine wave
-l,--nloops	specify number of loops to test, 0 = infinite
-s,--speaker	single speaker test. Values 1=Left, 2=right, etc
-S,--scale	Scale of generated test tones in percent (default=80)
";

const PLACES: [&str; 8] = [
    "Front Left",
    "Front Right",
    "Rear Left",
    "Rear Right",
    "Front Center",
    "LFE",
    "Side Left",
    "Side Right",
];

/// Noise with the same strength in each octave: the sum of random numbers, of which each one
/// changes half as often as the one before.
struct Noise {
    state: u64,
    count: u32,
    rows: [f64; 12],
}

impl Noise {
    fn next(&mut self) -> f64 {
        self.count = self.count.wrapping_add(1);
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        let value = (self.state >> 32) as f64 / f64::from(u32::MAX) * 2.0 - 1.0;
        let row = self.count.trailing_zeros() as usize % self.rows.len();
        self.rows[row] = value;
        self.rows.iter().sum::<f64>() / 6.0
    }
}

pub fn speaker_test() -> Outcome {
    const SECONDS: u32 = 3;
    let Some(found) = read_options(&SPEAKER_TEST, "speaker-test", SPEAKER_TEST_HELP)? else {
        return Ok(0);
    };
    let (mut device, mut rate, mut channels) = (String::from("default"), 48_000, 1);
    let (mut pitch, mut loops, mut speaker, mut scale) = (440.0, 0, 0, 80.0);
    let mut is_sine = false;
    for (letter, value) in &found.options {
        let text = shown(value.as_deref().unwrap_or_default());
        let wrong = || (1, format!("invalid value '{text}'"));
        let number = || text.parse::<u32>().map_err(|_| wrong());
        match letter {
            'D' => device = text,
            'r' => rate = number()?.clamp(4000, 192_000),
            'c' => channels = number()?.clamp(1, 8) as usize,
            'f' => {
                pitch = text
                    .parse::<f64>()
                    .map_err(|_| wrong())?
                    .clamp(30.0, 8000.0)
            }
            'l' => loops = number()?,
            's' => speaker = number()? as usize,
            'S' => scale = text.parse::<f64>().map_err(|_| wrong())?.clamp(0.0, 100.0),
            't' => {
                is_sine = match text.as_str() {
                    "sine" | "s" | "2" => true,
                    "pink" | "p" | "1" => false,
                    _ => {
                        println!("Invalid test type {text}");
                        return Ok(1);
                    }
                }
            }
            _ => {}
        }
    }
    if speaker > channels {
        return Err((1, format!("Invalid parameter for -s option.")));
    }
    let failed = |err: io::Error| (1, format!("Playback open error: {}", describe(&err)));
    let missing = || failed(io::Error::from_raw_os_error(libc::ENOENT));
    let target = Target::parse(&device).ok_or_else(missing)?;
    let mut options = OpenOptions::new();
    let sound = options
        .write(true)
        .open(target.path("dsp"))
        .map_err(failed)?;
    let is_real = !matches!(target, Target::Nothing);
    let format = Format {
        encoding: S16,
        rate,
        channels,
    };
    println!("\nspeaker-test {} (ristux)\n", env!("CARGO_PKG_VERSION"));
    println!("Playback device is {device}");
    println!("Stream parameters are {rate}Hz, S16_LE, {channels} channels");
    match is_sine {
        true => println!("Sine wave rate is {pitch:.4}Hz"),
        false => println!("Using 16 octaves of pink noise"),
    }
    if is_real {
        format.apply(&sound).map_err(failed)?;
        let mut room = [0i32; 4];
        ask(&sound, OUTPUT_ROOM, &mut room).map_err(failed)?;
        let frame = format.frame_size() as i32;
        println!("Periods = {}", room[1]);
        println!("was set period_size = {}", room[2] / frame);
        println!("was set buffer_size = {}", room[1] * room[2] / frame);
    }
    watch_signals();
    let mut noise = Noise {
        state: 0x2545_f491_4f6c_dd1d,
        count: 0,
        rows: [0.0; 12],
    };
    let mut round = 0;
    while !was_stopped() && (loops == 0 || round < loops) {
        for channel in 0..channels {
            if speaker != 0 && channel + 1 != speaker {
                continue;
            }
            println!(" {channel} - {}", PLACES[channel]);
            let mut index = 0;
            while index < rate * SECONDS && !was_stopped() {
                let mut data = Vec::new();
                for _ in 0..rate / 10 {
                    let value = match is_sine {
                        true => (f64::from(index) * pitch / f64::from(rate) * TAU).sin(),
                        false => noise.next(),
                    };
                    let value = (value * scale / 100.0 * f64::from(i16::MAX)) as i16;
                    for place in 0..channels {
                        let value = if place == channel { value } else { 0 };
                        data.extend(value.to_le_bytes());
                    }
                    index += 1;
                }
                let failed = |err: io::Error| (1, format!("Write error: {}", describe(&err)));
                write_sound(&sound, &data).map_err(failed)?;
            }
        }
        round += 1;
        if speaker != 0 {
            break;
        }
    }
    if was_stopped() {
        let _ = ask(&sound, RESET, &mut 0);
    } else if is_real {
        let _ = ask(&sound, SYNC, &mut 0);
    }
    Ok(0)
}

const AMIXER: Known = Known {
    short: "hc:D:dnqia:sRMv\u{1}\u{2}",
    long: &[
        ("help", '\u{1}'),
        ("version", '\u{2}'),
        ("card", 'c'),
        ("device", 'D'),
        ("debug", 'd'),
        ("nocheck", 'n'),
        ("quiet", 'q'),
        ("inactive", 'i'),
        ("abstract", 'a'),
        ("stdin", 's'),
        ("raw-volume", 'R'),
        ("mapped-volume", 'M'),
    ],
    // `5%-` is an operand, and so is `-3dB`.
    stops_early: true,
};

const AMIXER_HELP: &str = "\
Usage: amixer <options> [command]

Available options:
  -h,--help       this help
  -c,--card N     select the card
  -D,--device N   select the device, default 'default'
  -v,--version    print version of this program
  -q,--quiet      be quiet
  -s,--stdin      Read and execute commands from stdin sequentially

Available commands:
  scontrols       show all mixer simple controls
  scontents	  show contents of all mixer simple controls (default command)
  sset sID P      set contents for one mixer simple control
  sget sID        get contents for one mixer simple control
";

/// What has a volume.
#[derive(Clone, Copy, PartialEq)]
struct Control {
    name: &'static str,
    /// The numbers of OSS for the volume, and the bit that turns it off.
    number: u32,
    mute: i32,
}

const CONTROLS: [Control; 2] = [
    Control {
        name: "Master",
        number: VOLUME,
        mute: 1,
    },
    Control {
        name: "Capture",
        number: RECORDING,
        mute: 2,
    },
];

const MOST: i32 = 100;

struct Mixer {
    file: File,
    is_quiet: bool,
}

/// How strong a volume is, compared to the loudest. The kernel uses the square.
fn decibels(volume: i32) -> f64 {
    match volume {
        ..=0 => -99_999.99,
        volume => 40.0 * (f64::from(volume) / f64::from(MOST)).log10(),
    }
}

impl Mixer {
    fn get(&self, number: u32) -> Result<i32, (u8, String)> {
        let mut value = 0;
        let failed = |err: io::Error| (1, format!("Mixer load error: {}", describe(&err)));
        ask(&self.file, READ_MIXER | number, &mut value).map_err(failed)?;
        Ok(value)
    }

    fn set(&self, number: u32, mut value: i32) -> Result<(), (u8, String)> {
        let failed = |err: io::Error| (1, format!("Mixer write error: {}", describe(&err)));
        ask(&self.file, WRITE_MIXER | number, &mut value).map_err(failed)
    }

    fn controls(&self) -> Result<Vec<Control>, (u8, String)> {
        let known = self.get(MIXER_VOLUMES)?;
        let has = |control: &Control| known >> control.number & 1 != 0;
        Ok(CONTROLS.into_iter().filter(has).collect())
    }

    /// Finds `Master` or `'Master',0`. What Linux calls differently means the same here.
    fn find(&self, words: &[String]) -> Result<Control, (u8, String)> {
        let Some(wanted) = words.first() else {
            eprintln!("Specify a scontrol identifier: 'name',index");
            return Err((1, String::new()));
        };
        let (name, index) = wanted.rsplit_once(',').unwrap_or((wanted, "0"));
        let name = name.trim_matches('\'');
        let same = match name {
            "PCM" | "Speaker" | "Headphone" => "Master",
            "Mic" => "Capture",
            name => name,
        };
        let mut controls = self.controls()?.into_iter();
        controls
            .find(|it| it.name.eq_ignore_ascii_case(same) && index == "0")
            .ok_or_else(|| {
                let message = format!("Unable to find simple control '{name}',{index}\n");
                (1, message)
            })
    }

    fn show(&self, control: Control) -> Result<(), (u8, String)> {
        let sides = self.get(control.number)?;
        let is_on = self.get(MUTE)? & control.mute == 0;
        let (letter, kind) = match control.number {
            RECORDING => ('c', "Capture"),
            _ => ('p', "Playback"),
        };
        println!("Simple mixer control '{}',0", control.name);
        println!("  Capabilities: {letter}volume {letter}switch");
        println!("  {kind} channels: Front Left - Front Right");
        println!("  Limits: {kind} 0 - {MOST}");
        if control.number == VOLUME {
            println!("  Mono:");
        }
        for (side, volume) in [("Left", sides & 0xff), ("Right", sides >> 8 & 0xff)] {
            println!(
                "  Front {side}: {kind} {volume} [{volume}%] [{:.2}dB] [{}]",
                decibels(volume),
                if is_on { "on" } else { "off" }
            );
        }
        Ok(())
    }

    fn change(&self, control: Control, words: &[String]) -> Outcome {
        if words.is_empty() {
            eprintln!("Specify what you want to set...");
            return Err((1, String::new()));
        }
        let mut is_known = false;
        for word in words.iter().flat_map(|word| word.split_whitespace()) {
            let off = self.get(MUTE)?;
            let mute = control.mute;
            match word {
                "mute" | "off" | "nocap" => self.set(MUTE, off | mute)?,
                "unmute" | "on" | "cap" => self.set(MUTE, off & !mute)?,
                "toggle" => self.set(MUTE, off ^ mute)?,
                "playback" | "capture" | "front" => continue,
                _ => {
                    let old = self.get(control.number)?;
                    let (left, right) = word.split_once(',').unwrap_or((word, word));
                    let new = (changed(old & 0xff, left), changed(old >> 8 & 0xff, right));
                    let (Some(left), Some(right)) = new else {
                        continue;
                    };
                    self.set(control.number, left | right << 8)?;
                }
            }
            is_known = true;
        }
        if is_known && !self.is_quiet {
            self.show(control)?;
        }
        Ok(0)
    }

    fn run(&self, words: &[String]) -> Outcome {
        let (command, rest) = match words.split_first() {
            Some((command, rest)) => (command.as_str(), rest),
            None => ("scontents", words),
        };
        match command {
            "scontents" | "info" | "scontrols" => {
                for control in self.controls()? {
                    match command {
                        "scontrols" => println!("Simple mixer control '{}',0", control.name),
                        _ => self.show(control)?,
                    }
                }
            }
            "sget" | "get" => self.show(self.find(rest)?)?,
            "sset" | "set" => return self.change(self.find(rest)?, &rest[1..]),
            "controls" | "contents" | "cset" | "cget" | "sevents" | "events" => {
                return Err((1, format!("'{command}' does not exist on Ristux")));
            }
            _ => eprintln!("amixer: Unknown command '{command}'..."),
        }
        Ok(0)
    }
}

/// A volume after a change such as `30`, `30%`, `5%+`, or `3dB-`.
fn changed(old: i32, word: &str) -> Option<i32> {
    let (word, direction) = match word.strip_suffix(['+', '-']) {
        Some(rest) if word.ends_with('+') => (rest, 1),
        Some(rest) => (rest, -1),
        None => (word, 0),
    };
    let new = if let Some(number) = word.strip_suffix("dB") {
        let number: f64 = number.parse().ok()?;
        let wanted = match direction {
            0 => number,
            direction => decibels(old.max(1)) + number * f64::from(direction),
        };
        (10f64.powf(wanted / 40.0) * f64::from(MOST)).round() as i32
    } else {
        let number: i32 = word.strip_suffix('%').unwrap_or(word).parse().ok()?;
        match direction {
            0 => number,
            direction => old.saturating_add(number.saturating_mul(direction)),
        }
    };
    Some(new.clamp(0, MOST))
}

pub fn amixer() -> Outcome {
    let Some(found) = read_options(&AMIXER, "amixer", AMIXER_HELP)? else {
        return Ok(0);
    };
    let mut target = Target::Usual;
    let (mut is_quiet, mut reads_commands) = (false, false);
    for (letter, value) in &found.options {
        let text = shown(value.as_deref().unwrap_or_default());
        match letter {
            'c' => {
                target = Target::parse(&format!("hw:{text}")).ok_or_else(|| {
                    eprintln!("Invalid card number '{text}'.");
                    (1, String::new())
                })?;
            }
            'D' => {
                target = Target::parse(&text).ok_or_else(|| {
                    let message = "No such file or directory";
                    (1, format!("Mixer attach {text} error: {message}"))
                })?;
            }
            'q' => is_quiet = true,
            's' => reads_commands = true,
            'v' => {
                println!("amixer version {} (ristux)", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            _ => {}
        }
    }
    let failed = |err: io::Error| {
        let message = format!("Mixer attach default error: {}", describe(&err));
        (1, message)
    };
    let mixer = Mixer {
        file: File::open(target.path("mixer")).map_err(failed)?,
        is_quiet,
    };
    if reads_commands {
        let mut status = 0;
        for line in io::stdin().lines() {
            let line = line.map_err(failed)?;
            let words: Vec<_> = line.split_whitespace().map(String::from).collect();
            if !words.is_empty() && !words[0].starts_with('#') {
                status = mixer.run(&words)?;
            }
        }
        return Ok(status);
    }
    let words: Vec<_> = found.rest.iter().map(|word| shown(word)).collect();
    mixer.run(&words)
}
