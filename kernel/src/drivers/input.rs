//! Keyboards, mice, and other things with keys, whatever drives them. The console types what
//! their keys say, and programs read their events from `/dev/input`. The numbers of keys and
//! axes, and the events, are those of Linux.

use alloc::{
    collections::VecDeque,
    string::String,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    fmt::Write,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    fs::{FsResult, PollReady, VfsError, special::new_id},
    sched::{self, Event},
    sync::spinlock::SpinLock,
    time::{now_nanos, uptime_millis, uptime_nanos},
    tty,
};

pub const BUS_USB: u16 = 0x03;
pub const BUS_PS2: u16 = 0x11;

// Kinds of events.
pub const REPORT: u16 = 0;
pub const KEY: u16 = 1;
pub const RELATIVE: u16 = 2;
pub const ABSOLUTE: u16 = 3;
const REPEAT: u16 = 0x14;
/// The code of a report that says that events were lost.
const DROPPED: u16 = 3;

pub const KEY_POWER: u16 = 116;
pub const KEY_SLEEP: u16 = 142;
pub const KEY_WAKE: u16 = 143;
/// The buttons of a mouse follow each other.
pub const BUTTON_LEFT: u16 = 0x110;
const KEYS: usize = 0x300;

pub const RELATIVE_SIDEWAYS: u16 = 6;
pub const RELATIVE_WHEEL: u16 = 8;

pub const REPEAT_DELAY_MS: u64 = 500;
pub const REPEAT_INTERVAL_MS: u64 = 40;
/// How often to look while a key is held, and otherwise.
const SHORT: u64 = 10_000_000;
const LONG: u64 = 10_000_000_000;

const EVENT_SIZE: usize = 24;
/// Events that wait for a program that does not read them.
const MOST_EVENTS: usize = 1024;

/// What a device can say.
#[derive(Clone, Default)]
pub struct Kinds {
    keys: [u64; KEYS / 64],
    relative: u32,
    /// Axes with their lowest and highest values.
    pub absolute: Vec<(u16, i32, i32)>,
}

impl Kinds {
    pub fn add_key(&mut self, code: u16) {
        if let Some(word) = self.keys.get_mut(usize::from(code) / 64) {
            *word |= 1 << (code % 64);
        }
    }

    pub fn add_relative(&mut self, axis: u16) {
        self.relative |= 1 << axis;
    }

    pub fn add_absolute(&mut self, axis: u16, lowest: i32, highest: i32) {
        if !self.absolute.iter().any(|known| known.0 == axis) {
            self.absolute.push((axis, lowest, highest));
        }
    }

    fn has_keys(&self) -> bool {
        self.keys.iter().any(|word| *word != 0)
    }

    /// The codes for a kind of event as a set of bits, or for 0 the kinds.
    pub fn bits(&self, kind: u16) -> Vec<u64> {
        let axes = |bits: u64, axis: &(u16, i32, i32)| bits | 1 << axis.0;
        let absolute = self.absolute.iter().fold(0, axes);
        match kind {
            0 => {
                let has = |kind: u16, is_there: bool| u64::from(is_there) << kind;
                let bits = 1
                    | has(KEY, self.has_keys())
                    | has(RELATIVE, self.relative != 0)
                    | has(ABSOLUTE, absolute != 0)
                    | has(REPEAT, self.keys[0] != 0);
                alloc::vec![bits]
            }
            KEY => self.keys.to_vec(),
            RELATIVE => alloc::vec![self.relative.into()],
            ABSOLUTE => alloc::vec![absolute],
            _ => Vec::new(),
        }
    }
}

pub struct Identity {
    pub name: String,
    /// Where it is plugged in.
    pub place: String,
    pub serial: String,
    pub bus: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub kinds: Kinds,
    /// Whether it sends a key again while it is held.
    pub repeats_itself: bool,
}

/// A device that is plugged in.
pub struct Source {
    /// The one in the name in `/dev/input`.
    pub number: usize,
    pub identity: Identity,
    state: SpinLock<State>,
}

#[derive(Default)]
struct State {
    pressed: Vec<u16>,
    /// The last value of each axis.
    positions: Vec<(u16, i32)>,
    /// Events since the last report.
    pending: Vec<(u16, u16, i32)>,
    readers: Vec<Weak<Reader>>,
    /// The only reader that gets events while its console is in front, if it wants that.
    owner: Option<Owner>,
    is_gone: bool,
}

#[derive(Clone, Copy)]
struct Owner {
    id: usize,
    console: Option<usize>,
}

/// Whether something that belongs to a console, or to none, gets the input now.
fn is_in_front(console: Option<usize>) -> bool {
    console.is_none_or(|console| console == crate::console::front())
}

static SOURCES: SpinLock<Vec<Arc<Source>>> = SpinLock::new(Vec::new());
/// The key that is held, by its device, and when it repeats next.
static HELD: SpinLock<Option<(Arc<Source>, u16, u64)>> = SpinLock::new(None);
/// Whether changes show in `/dev/input`. Those from before are added at once.
static HAS_FILES: AtomicBool = AtomicBool::new(false);

/// Everything that is plugged in.
pub fn all() -> Vec<Arc<Source>> {
    SOURCES.lock().clone()
}

pub fn add(identity: Identity) -> Arc<Source> {
    let source = {
        let mut sources = SOURCES.lock();
        let is_used = |number: usize| sources.iter().any(|source| source.number == number);
        let number = (0..).find(|number| !is_used(*number)).unwrap_or(0);
        let source = Arc::new(Source {
            number,
            identity,
            state: SpinLock::new(State::default()),
        });
        sources.push(source.clone());
        source
    };
    refresh();
    source
}

/// Forgets a device that was unplugged, and releases its keys.
pub fn remove(source: &Arc<Source>) {
    let pressed = source.state.lock().pressed.clone();
    for code in pressed {
        source.key(code, false);
    }
    source.end_report();
    let readers = {
        let mut state = source.state.lock();
        state.is_gone = true;
        state.readers()
    };
    for reader in readers {
        sched::notify(Event::Special(reader.id));
    }
    SOURCES.lock().retain(|other| !Arc::ptr_eq(other, source));
    refresh();
}

fn refresh() {
    if HAS_FILES.load(Ordering::Acquire) {
        crate::fs::refresh_input_devices();
    }
}

/// Another console came to the front. The programs on the last one hear that all keys are
/// released, because they do not hear when that happens.
pub fn leave(console: usize) {
    for source in all() {
        let readers = {
            let mut state = source.state.lock();
            let mut events: Vec<_> = state.pressed.iter().map(|code| (KEY, *code, 0)).collect();
            if events.is_empty() {
                continue;
            }
            events.push((REPORT, 0, 0));
            let mut readers = state.readers();
            readers.retain(|reader| reader.console == Some(console));
            for reader in &readers {
                reader.add(&events);
            }
            readers
        };
        for reader in readers {
            sched::notify(Event::Special(reader.id));
        }
    }
}

impl State {
    /// The reader that has the device for itself now.
    fn owner(&self) -> Option<usize> {
        self.owner
            .filter(|owner| is_in_front(owner.console))
            .map(|owner| owner.id)
    }

    fn readers(&mut self) -> Vec<Arc<Reader>> {
        self.readers.retain(|reader| reader.strong_count() > 0);
        self.readers.iter().filter_map(Weak::upgrade).collect()
    }
}

impl Source {
    // These may be called by an interrupt.

    pub fn key(self: &Arc<Self>, code: u16, is_pressed: bool) {
        let (was_pressed, has_owner) = {
            let mut state = self.state.lock();
            let position = state.pressed.iter().position(|other| *other == code);
            let value = match (position, is_pressed) {
                (None, true) => {
                    state.pressed.push(code);
                    1
                }
                (Some(position), false) => {
                    state.pressed.remove(position);
                    0
                }
                // Mice say it with every movement.
                (Some(_), true) if code >= BUTTON_LEFT => return,
                (Some(_), true) => 2,
                (None, false) => return,
            };
            state.pending.push((KEY, code, value));
            (position.is_some(), state.owner().is_some())
        };
        if !self.identity.repeats_itself && code < BUTTON_LEFT {
            let mut held = HELD.lock();
            if is_pressed && !was_pressed {
                *held = Some((self.clone(), code, uptime_millis() + REPEAT_DELAY_MS));
                drop(held);
                wake();
            } else if held
                .as_ref()
                .is_some_and(|held| Arc::ptr_eq(&held.0, self) && held.1 == code && !is_pressed)
            {
                *held = None;
            }
        }
        // The console always hears that a key is released, in case that it was pressed there.
        if !switches_console(code, is_pressed) && !(has_owner && is_pressed) {
            type_key(code, is_pressed);
        }
    }

    pub fn relative(&self, axis: u16, value: i32) {
        if value != 0 {
            self.state.lock().pending.push((RELATIVE, axis, value));
        }
    }

    pub fn absolute(&self, axis: u16, value: i32) {
        let mut state = self.state.lock();
        let known = state.positions.iter().position(|known| known.0 == axis);
        match known {
            Some(index) if state.positions[index].1 == value => return,
            Some(index) => state.positions[index].1 = value,
            None => state.positions.push((axis, value)),
        }
        state.pending.push((ABSOLUTE, axis, value));
    }

    /// All changes since the last call belong together.
    pub fn end_report(&self) {
        let (readers, events) = {
            let mut state = self.state.lock();
            if state.pending.is_empty() {
                return;
            }
            let mut events = core::mem::take(&mut state.pending);
            events.push((REPORT, 0, 0));
            let owner = state.owner();
            let mut readers = state.readers();
            readers.retain(|reader| {
                is_in_front(reader.console) && owner.is_none_or(|owner| owner == reader.id)
            });
            // In the order in which they happen, also if two threads report something.
            for reader in &readers {
                reader.add(&events);
            }
            (readers, events)
        };
        crate::entropy::mix_interrupt_sample(events.len() as u64);
        for reader in readers {
            sched::notify(Event::Special(reader.id));
        }
    }

    pub fn pressed(&self) -> Vec<u16> {
        self.state.lock().pressed.clone()
    }

    pub fn position(&self, axis: u16) -> i32 {
        let state = self.state.lock();
        let mut positions = state.positions.iter();
        positions
            .find(|known| known.0 == axis)
            .map_or(0, |known| known.1)
    }
}

/// An open file in `/dev/input`.
pub struct Reader {
    pub id: usize,
    pub source: Arc<Source>,
    /// It hears nothing while another console is in front.
    console: Option<usize>,
    queue: SpinLock<Queue>,
}

struct Queue {
    /// Somebody took the device away from whoever has the file.
    is_revoked: bool,
    events: VecDeque<[u8; EVENT_SIZE]>,
    /// Whether times are since the start of the computer and not since 1970.
    is_monotonic: bool,
}

/// Opens the device with a number, for a program on a console or elsewhere.
pub fn open(number: usize, console: Option<usize>) -> FsResult<Arc<Reader>> {
    let source = SOURCES
        .lock()
        .iter()
        .find(|source| source.number == number)
        .cloned()
        .ok_or(VfsError::NoDevice)?;
    let reader = Arc::new(Reader {
        id: new_id(),
        source,
        console,
        queue: SpinLock::new(Queue {
            is_revoked: false,
            events: VecDeque::new(),
            is_monotonic: false,
        }),
    });
    let mut state = reader.source.state.lock();
    state.readers.push(Arc::downgrade(&reader));
    drop(state);
    Ok(reader)
}

impl Reader {
    fn add(&self, events: &[(u16, u16, i32)]) {
        let mut queue = self.queue.lock();
        if queue.is_revoked {
            return;
        }
        let micros = match queue.is_monotonic {
            true => uptime_nanos(),
            false => now_nanos(),
        } / 1000;
        let encode = |(kind, code, value): (u16, u16, i32)| {
            let mut bytes = [0; EVENT_SIZE];
            bytes[..8].copy_from_slice(&(micros / 1_000_000).to_le_bytes());
            bytes[8..16].copy_from_slice(&(micros % 1_000_000).to_le_bytes());
            bytes[16..18].copy_from_slice(&kind.to_le_bytes());
            bytes[18..20].copy_from_slice(&code.to_le_bytes());
            bytes[20..].copy_from_slice(&value.to_le_bytes());
            bytes
        };
        if queue.events.len() + events.len() > MOST_EVENTS {
            queue.events.clear();
            queue.events.push_back(encode((REPORT, DROPPED, 0)));
        }
        queue.events.extend(events.iter().copied().map(encode));
    }

    pub fn read(&self, output: &mut [u8]) -> FsResult<usize> {
        if self.is_gone() {
            return Err(VfsError::Gone);
        }
        let (places, _) = output.as_chunks_mut::<EVENT_SIZE>();
        if places.is_empty() {
            return Err(VfsError::Invalid);
        }
        let mut queue = self.queue.lock();
        let mut count = 0;
        for place in places {
            let Some(event) = queue.events.pop_front() else {
                break;
            };
            *place = event;
            count += EVENT_SIZE;
        }
        if count == 0 {
            return Err(VfsError::WouldBlock);
        }
        Ok(count)
    }

    pub fn poll(&self) -> PollReady {
        let is_gone = self.is_gone();
        PollReady {
            read: is_gone || !self.queue.lock().events.is_empty(),
            write: false,
            error: is_gone,
            hangup: is_gone,
        }
    }

    /// Whether there is nothing more to hear, because of `revoke` or because it was unplugged.
    pub fn is_gone(&self) -> bool {
        self.queue.lock().is_revoked || self.source.state.lock().is_gone
    }

    /// Takes the device away from everybody who has this open file, for good. A session ends with
    /// it, whatever its programs did with their files.
    pub fn revoke(&self) {
        {
            let mut queue = self.queue.lock();
            queue.is_revoked = true;
            queue.events.clear();
        }
        let _ = self.release();
        sched::notify(Event::Special(self.id));
    }

    /// Chooses the clock for the times. What is waiting has the other one, and gets lost.
    pub fn set_monotonic(&self, is_monotonic: bool) {
        let mut queue = self.queue.lock();
        if queue.is_monotonic != is_monotonic {
            queue.is_monotonic = is_monotonic;
            queue.events.clear();
        }
    }

    /// Gets all events alone from now on. Not even the console gets them then.
    pub fn grab(&self) -> FsResult<()> {
        let pressed = {
            let mut state = self.source.state.lock();
            if state.owner.is_some() {
                return Err(VfsError::Busy);
            }
            state.owner = Some(Owner {
                id: self.id,
                console: self.console,
            });
            state.pressed.clone()
        };
        // The console will not see that they are released.
        for code in pressed {
            type_key(code, false);
        }
        Ok(())
    }

    pub fn release(&self) -> FsResult<()> {
        let mut state = self.source.state.lock();
        if state.owner.map(|owner| owner.id) != Some(self.id) {
            return Err(VfsError::Invalid);
        }
        state.owner = None;
        Ok(())
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

/// Scancodes of the first set for the numbers from 96, which come after 0xe0. The numbers up
/// to 88 are the same.
pub const EXTENDED: [u8; 32] = [
    0x1c, 0x1d, 0x35, 0x37, 0x38, 0, 0x47, 0x48, 0x49, 0x4b, 0x4d, 0x4f, 0x50, 0x51, 0x52,
    0x53, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x5b, 0x5c, 0x5d,
];
pub const FIRST_EXTENDED: u16 = 96;
pub const LAST_PLAIN: u16 = 88;
/// One more key of Brazilian and Japanese keyboards, and its scancode.
pub const KEY_RO: (u16, u8) = (89, 0x73);

/// `Ctrl`, `Alt`, and a function key bring a console to the front. No program can prevent it, so
/// that there is always a way out. Without `Ctrl` it only works where there is text, because
/// desktops use `Alt+F4` and the like. Returns whether this was such a key.
fn switches_console(code: u16, is_pressed: bool) -> bool {
    const ALT: u16 = 56;
    const LEFT_CTRL: u16 = 29;
    const RIGHT_CTRL: u16 = 97;
    const F1: u16 = 59;
    static IS_ALT_HELD: AtomicBool = AtomicBool::new(false);
    static IS_CTRL_HELD: AtomicBool = AtomicBool::new(false);
    match code {
        ALT => IS_ALT_HELD.store(is_pressed, Ordering::Relaxed),
        LEFT_CTRL | RIGHT_CTRL => IS_CTRL_HELD.store(is_pressed, Ordering::Relaxed),
        _ => {}
    }
    let number = usize::from(code.wrapping_sub(F1));
    if !is_pressed || number >= crate::console::COUNT || !IS_ALT_HELD.load(Ordering::Relaxed) {
        return false;
    }
    let has_picture = crate::console::picture::is_on(crate::console::front());
    if has_picture && !IS_CTRL_HELD.load(Ordering::Relaxed) {
        return false;
    }
    tty::show(number);
    true
}

/// Gives a key to the console.
fn type_key(code: u16, is_pressed: bool) {
    const RELEASED: u8 = 0x80;
    let release = if is_pressed { 0 } else { RELEASED };
    if (1..=LAST_PLAIN).contains(&code) {
        super::keyboard::receive(code as u8 | release);
    } else if code == KEY_RO.0 {
        super::keyboard::receive(KEY_RO.1 | release);
    } else if let Some(index) = code.checked_sub(FIRST_EXTENDED)
        && let Some(scancode) = EXTENDED.get(usize::from(index))
        && *scancode != 0
    {
        super::keyboard::receive(0xe0);
        super::keyboard::receive(scancode | release);
    }
}

pub fn start() {
    HAS_FILES.store(true, Ordering::Release);
    refresh();
    if !sched::start_server(serve) {
        crate::println!("No memory for the thread that repeats keys.");
    }
}

/// The console has a key to repeat.
pub fn wake() {
    sched::notify(Event::Input);
}

/// Repeats the keys that are held.
extern "C" fn serve(_: usize) {
    loop {
        let changes = sched::changes(Event::Input);
        let now = uptime_millis();
        let due = {
            let mut held = HELD.lock();
            held.as_mut()
                .filter(|(.., next)| now >= *next)
                .map(|(source, code, next)| {
                    *next = now + REPEAT_INTERVAL_MS;
                    (source.clone(), *code)
                })
        };
        if let Some((source, code)) = due {
            source.repeat(code);
        }
        let is_busy = tty::poll_key_repeats() || HELD.lock().is_some();
        let deadline = uptime_nanos() + if is_busy { SHORT } else { LONG };
        let _ = sched::wait_without_signals(&[Event::Input], Some(deadline), || {
            (sched::changes(Event::Input) != changes).then_some(())
        });
    }
}

impl Source {
    fn repeat(self: &Arc<Self>, code: u16) {
        // It may have been released just now.
        if self.state.lock().pressed.contains(&code) {
            self.key(code, true);
            self.end_report();
        }
    }
}

/// The text of `/proc/bus/input/devices`.
pub fn describe() -> String {
    let mut text = String::new();
    for source in all() {
        let identity = &source.identity;
        let _ = write!(
            text,
            "I: Bus={:04x} Vendor={:04x} Product={:04x} Version={:04x}\nN: Name=\"{}\"\n\
             P: Phys={}\nS: Sysfs=\nU: Uniq={}\nH: Handlers=event{} \nB: PROP=0\n",
            identity.bus,
            identity.vendor,
            identity.product,
            identity.version,
            identity.name,
            identity.place,
            identity.serial,
            source.number
        );
        for (kind, name) in [
            (0, "EV"),
            (KEY, "KEY"),
            (RELATIVE, "REL"),
            (ABSOLUTE, "ABS"),
        ] {
            let mut words = identity.kinds.bits(kind);
            while words.last() == Some(&0) {
                words.pop();
            }
            if words.is_empty() {
                continue;
            }
            let _ = write!(text, "B: {name}=");
            for (index, word) in words.iter().rev().enumerate() {
                let _ = write!(text, "{}{word:x}", if index == 0 { "" } else { " " });
            }
            text.push('\n');
        }
        text.push('\n');
    }
    text
}
