//! Keyboards, mice, and other things with keys: each says in a descriptor what the bits of its
//! reports mean. Section numbers refer to the HID specification 1.11.

use alloc::{boxed::Box, string::ToString, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::{
    Error, Result,
    device::{
        Attached, Configuration, Device, GET_INTERFACE, REQUEST_GET_DESCRIPTOR, Setting, Transfer,
    },
    hub,
    pipe::{Buffer, Pipe},
};
use crate::{
    drivers::input::{self, Kinds, Source},
    sync::spinlock::SpinLock,
};

const CLASS_HID: u8 = 3;
/// It can also use the simple reports for the firmware.
const SUBCLASS_BOOT: u8 = 1;
const PROTOCOL_KEYBOARD: u8 = 1;

const SET_INTERFACE: u8 = 0x21;
const SET_IDLE: u8 = 10;
const SET_PROTOCOL: u8 = 11;
const FULL_REPORTS: u16 = 1;
const BOOT_REPORTS: u16 = 0;
const DESCRIPTOR_HID: u8 = 0x21;
const DESCRIPTOR_REPORT: u16 = 0x2200;
const MOST_DESCRIPTOR: usize = 4096;

/// Reports that a device can deliver while the kernel is busy.
const REPORTS: usize = 16;
/// Errors in a row before a device is given up.
const MAX_ERRORS: u32 = 8;

const PAGE_DESKTOP: u32 = 0x01;
const PAGE_KEYS: u32 = 0x07;
const PAGE_BUTTONS: u32 = 0x09;
const PAGE_MEDIA: u32 = 0x0c;
/// A keyboard reports this for every key when too many are held.
const TOO_MANY_KEYS: u32 = PAGE_KEYS << 16 | 1;

/// The reports of a keyboard for the firmware, for one whose own descriptor makes no sense.
const BOOT_KEYBOARD: &[u8] = &[
    0x05, 0x07, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02,
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06, 0x75, 0x08, 0x15, 0x00, 0x26, 0xff, 0x00, 0x19,
    0x00, 0x29, 0xff, 0x81, 0x00,
];

/// Values of the same size in a report that follow each other.
struct Field {
    report: u8,
    /// Where it starts.
    bit: usize,
    size: usize,
    count: usize,
    /// What the values mean, by position. The last one is also for all after it. Values that
    /// name a key instead are the positions here.
    usages: Vec<u32>,
    is_list: bool,
    is_relative: bool,
    lowest: i32,
    highest: i32,
}

/// What the reports of a device look like.
struct Layout {
    fields: Vec<Field>,
    has_numbers: bool,
}

impl Layout {
    /// Reads a report descriptor (6.2.2).
    fn parse(mut bytes: &[u8]) -> Option<Self> {
        /// More than that is an attack or an accident.
        const MOST_USAGES: usize = 1024;
        const MOST_BITS: usize = 8 * 4096;
        #[derive(Clone, Copy, Default)]
        struct Global {
            page: u32,
            lowest: i32,
            highest: i32,
            size: usize,
            report: u8,
            count: usize,
        }
        let mut layout = Self {
            fields: Vec::new(),
            has_numbers: false,
        };
        let mut global = Global::default();
        let mut stack = Vec::new();
        let mut usages: Vec<u32> = Vec::new();
        let mut first = 0;
        // The length of each kind of report so far.
        let mut lengths: Vec<(u8, usize)> = Vec::new();
        while let [prefix, rest @ ..] = bytes {
            if *prefix == 0xfe {
                // A long item, of which none are defined.
                let len = usize::from(*rest.first()?) + 2;
                bytes = rest.get(len..)?;
                continue;
            }
            let len = [0, 1, 2, 4][usize::from(prefix & 0b11)];
            let (data, rest) = rest.split_at_checked(len)?;
            bytes = rest;
            let mut word = [0; 4];
            word[..len].copy_from_slice(data);
            let value = u32::from_le_bytes(word);
            let signed = match len {
                1 => i32::from(value as i8),
                2 => i32::from(value as i16),
                _ => value as i32,
            };
            let usage = match len {
                4 => value,
                _ => global.page << 16 | value,
            };
            match prefix & !0b11 {
                0x04 => global.page = value & 0xffff,
                0x14 => global.lowest = signed,
                0x24 => {
                    // Some mean a value without a sign.
                    let is_negative = signed < global.lowest;
                    global.highest = if is_negative { value as i32 } else { signed };
                }
                0x74 => global.size = value as usize,
                0x84 => {
                    global.report = value as u8;
                    layout.has_numbers = true;
                }
                0x94 => global.count = value as usize,
                0xa4 if stack.len() < 16 => stack.push(global),
                0xb4 => global = stack.pop()?,
                0x08 if usages.len() < MOST_USAGES => usages.push(usage),
                0x18 => first = usage,
                0x28 => {
                    let room = MOST_USAGES - usages.len().min(MOST_USAGES);
                    usages.extend((first..=usage).take(room));
                }
                0x80 => {
                    let known = lengths
                        .iter()
                        .position(|(report, _)| *report == global.report);
                    let index = known.unwrap_or_else(|| {
                        lengths.push((global.report, 0));
                        lengths.len() - 1
                    });
                    let bits = global.size.checked_mul(global.count)?;
                    let start = lengths[index].1;
                    lengths[index].1 = start.checked_add(bits).filter(|end| *end <= MOST_BITS)?;
                    let is_constant = value & 1 != 0;
                    let is_usable = !is_constant && (1..=32).contains(&global.size);
                    if is_usable && global.count > 0 && !usages.is_empty() {
                        layout.fields.push(Field {
                            report: global.report,
                            bit: start,
                            size: global.size,
                            count: global.count,
                            usages: core::mem::take(&mut usages),
                            is_list: value & 1 << 1 == 0,
                            is_relative: value & 1 << 2 != 0,
                            lowest: global.lowest,
                            highest: global.highest,
                        });
                    }
                }
                _ => {}
            }
            // All of these belong only to the next main item.
            if prefix & 0b1100 == 0 {
                usages.clear();
                first = 0;
            }
        }
        Some(layout)
    }

    /// What a device with these reports can say.
    fn kinds(&self) -> Kinds {
        let mut kinds = Kinds::default();
        for field in &self.fields {
            for usage in &field.usages {
                match meaning(*usage, field.is_relative) {
                    Some(Meaning::Key(code)) => kinds.add_key(code),
                    Some(Meaning::Relative(axis)) if !field.is_list => kinds.add_relative(axis),
                    Some(Meaning::Absolute(axis)) if !field.is_list => {
                        kinds.add_absolute(axis, field.lowest, field.highest);
                    }
                    _ => {}
                }
            }
        }
        kinds
    }
}

impl Field {
    /// The value at a position, or nothing if the report is too short.
    fn value(&self, report: &[u8], index: usize) -> Option<i32> {
        let start = self.bit + index * self.size;
        let mut value = 0u64;
        for (shift, byte) in (start / 8..=(start + self.size - 1) / 8).enumerate() {
            value |= u64::from(*report.get(byte)?) << (shift * 8);
        }
        let value = (value >> (start % 8)) & ((1 << self.size) - 1);
        let is_negative = self.lowest < 0 && value >> (self.size - 1) != 0;
        let sign = if is_negative { !0 << self.size } else { 0 };
        Some((value | sign) as i32)
    }

    fn usage(&self, index: usize) -> Option<u32> {
        self.usages.get(index).or(self.usages.last()).copied()
    }
}

enum Meaning {
    Key(u16),
    Relative(u16),
    Absolute(u16),
}

fn meaning(usage: u32, is_relative: bool) -> Option<Meaning> {
    let (page, id) = (usage >> 16, usage & 0xffff);
    let key = match page {
        PAGE_KEYS => match id {
            0xe0..=0xe7 => MODIFIERS[id as usize - 0xe0],
            _ => u16::from(*KEYS.get(id as usize)?),
        },
        PAGE_BUTTONS => match id {
            1..=16 => input::BUTTON_LEFT + id as u16 - 1,
            _ => 0,
        },
        PAGE_MEDIA if id == 0x238 && is_relative => {
            return Some(Meaning::Relative(input::RELATIVE_SIDEWAYS));
        }
        PAGE_MEDIA => MEDIA.iter().find(|entry| entry.0 == id)?.1,
        PAGE_DESKTOP => match id {
            // X, Y, and the wheel.
            0x30 | 0x31 => {
                let axis = id as u16 - 0x30;
                return Some(match is_relative {
                    true => Meaning::Relative(axis),
                    false => Meaning::Absolute(axis),
                });
            }
            0x38 if is_relative => return Some(Meaning::Relative(input::RELATIVE_WHEEL)),
            0x81 => input::KEY_POWER,
            0x82 => input::KEY_SLEEP,
            0x83 => input::KEY_WAKE,
            _ => 0,
        },
        _ => 0,
    };
    (key != 0).then_some(Meaning::Key(key))
}

/// The left ones, then the right ones: Ctrl, Shift, Alt, and the one with a logo.
const MODIFIERS: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// The numbers that Linux has for the keys on page 7.
const KEYS: [u8; 0x92] = {
    let mut keys = [0; 0x92];
    // From A to the arrows.
    let first: [u8; 98] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 43, 39,
        40, 41, 51, 52, 53, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, 99, 70, 119, 110,
        102, 104, 111, 107, 109, 106, 105, 108, 103, 69, 98, 55, 74, 78, 96, 79, 80, 81, 75, 76,
        77, 71, 72, 73, 82, 83, 86, 127,
    ];
    let mut index = 0;
    while index < first.len() {
        keys[index + 4] = first[index];
        index += 1;
    }
    // Power, `=` of the keypad, F13 to F24, the volume, and those of Japan and Korea.
    let others: [(usize, u8); 26] = [
        (0x66, 116),
        (0x67, 117),
        (0x68, 183),
        (0x69, 184),
        (0x6a, 185),
        (0x6b, 186),
        (0x6c, 187),
        (0x6d, 188),
        (0x6e, 189),
        (0x6f, 190),
        (0x70, 191),
        (0x71, 192),
        (0x72, 193),
        (0x73, 194),
        (0x7f, 113),
        (0x80, 115),
        (0x81, 114),
        (0x85, 121),
        (0x87, 89),
        (0x88, 93),
        (0x89, 124),
        (0x8a, 92),
        (0x8b, 94),
        (0x90, 122),
        (0x91, 123),
        (0, 0),
    ];
    let mut index = 0;
    while index < others.len() {
        keys[others[index].0] = others[index].1;
        index += 1;
    }
    keys
};

/// The same for page 12.
const MEDIA: &[(u32, u16)] = &[
    (0x030, 116),
    (0x032, 142),
    (0x06f, 225),
    (0x070, 224),
    (0x0b0, 207),
    (0x0b1, 201),
    (0x0b5, 163),
    (0x0b6, 165),
    (0x0b7, 166),
    (0x0b8, 161),
    (0x0cd, 164),
    (0x0e2, 113),
    (0x0e9, 115),
    (0x0ea, 114),
    (0x183, 171),
    (0x18a, 155),
    (0x192, 140),
    (0x194, 144),
    (0x221, 217),
    (0x223, 172),
    (0x224, 158),
    (0x225, 159),
    (0x226, 128),
    (0x227, 173),
    (0x22a, 156),
];

/// Turns reports into events.
struct Decoder {
    layout: Layout,
    /// What is pressed in each kind of report.
    pressed: Vec<(u8, Vec<u32>)>,
}

#[derive(Debug, PartialEq)]
enum Change {
    Key(u16, bool),
    Relative(u16, i32),
    Absolute(u16, i32),
}

impl Decoder {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            pressed: Vec::new(),
        }
    }

    fn report(&mut self, bytes: &[u8]) -> Vec<Change> {
        let (number, bytes) = match bytes {
            [number, rest @ ..] if self.layout.has_numbers => (*number, rest),
            bytes => (0, bytes),
        };
        let mut changes = Vec::new();
        let mut pressed = Vec::new();
        for field in self
            .layout
            .fields
            .iter()
            .filter(|field| field.report == number)
        {
            for index in 0..field.count {
                let Some(value) = field.value(bytes, index) else {
                    break;
                };
                if field.is_list {
                    let position = value.checked_sub(field.lowest);
                    let position = position.and_then(|position| usize::try_from(position).ok());
                    let usage = position.and_then(|position| field.usages.get(position));
                    if usage == Some(&TOO_MANY_KEYS) {
                        return Vec::new();
                    }
                    pressed.extend(usage);
                    continue;
                }
                let Some(usage) = field.usage(index) else {
                    continue;
                };
                match meaning(usage, field.is_relative) {
                    Some(Meaning::Key(_)) if value != 0 => pressed.push(usage),
                    Some(Meaning::Relative(axis)) if value != 0 => {
                        changes.push(Change::Relative(axis, value));
                    }
                    Some(Meaning::Absolute(axis)) => changes.push(Change::Absolute(axis, value)),
                    _ => {}
                }
            }
        }
        let known = self
            .pressed
            .iter()
            .position(|(report, _)| *report == number);
        let index = known.unwrap_or_else(|| {
            self.pressed.push((number, Vec::new()));
            self.pressed.len() - 1
        });
        let before = core::mem::replace(&mut self.pressed[index].1, pressed);
        let now = &self.pressed[index].1;
        let mut add = |usage: u32, is_pressed| {
            if let Some(Meaning::Key(code)) = meaning(usage, false) {
                changes.push(Change::Key(code, is_pressed));
            }
        };
        for usage in before.iter().filter(|usage| !now.contains(usage)) {
            add(*usage, false);
        }
        for usage in now.iter().filter(|usage| !before.contains(usage)) {
            add(*usage, true);
        }
        changes
    }
}

/// What the thread for events uses.
struct Receiver {
    decoder: SpinLock<Decoder>,
    source: Arc<Source>,
    is_stuck: AtomicBool,
    errors: AtomicU32,
}

impl Receiver {
    fn listen(&self, pipe: &Pipe) {
        while let Some(result) = pipe.take() {
            match result {
                Ok((buffer, len)) => {
                    self.errors.store(0, Ordering::Relaxed);
                    let changes = self.decoder.lock().report(&buffer[..len]);
                    for change in changes {
                        match change {
                            Change::Key(code, is_pressed) => self.source.key(code, is_pressed),
                            Change::Relative(axis, value) => self.source.relative(axis, value),
                            Change::Absolute(axis, value) => self.source.absolute(axis, value),
                        }
                    }
                    self.source.end_report();
                    let _ = pipe.submit(buffer, pipe.max_packet);
                }
                Err(Error::Gone) => {}
                Err(_) => {
                    self.is_stuck.store(true, Ordering::Release);
                    hub::wake();
                }
            }
        }
    }
}

struct Hid {
    device: Arc<Device>,
    pipe: Arc<Pipe>,
    receiver: Arc<Receiver>,
}

impl Hid {
    fn queue(&self) -> Result<()> {
        for _ in 0..REPORTS {
            let len = self.pipe.max_packet;
            self.pipe.submit(Buffer::new(len)?, len)?;
        }
        Ok(())
    }
}

impl Attached for Hid {
    fn detach(&self) {
        input::remove(&self.receiver.source);
    }

    fn tend(&self) {
        if !self.receiver.is_stuck.swap(false, Ordering::Acquire) {
            return;
        }
        let errors = self.receiver.errors.fetch_add(1, Ordering::Relaxed);
        if errors < MAX_ERRORS && self.device.revive(&self.pipe).is_ok() {
            let _ = self.queue();
        }
    }
}

pub fn fits(setting: &Setting) -> bool {
    setting.class[0] == CLASS_HID && setting.endpoint(Transfer::Interrupt, true).is_some()
}

pub fn start(
    device: &Arc<Device>,
    _: &Configuration,
    setting: &Setting,
) -> Result<Arc<dyn Attached>> {
    let endpoint = setting
        .endpoint(Transfer::Interrupt, true)
        .ok_or(Error::Nonsense)?;
    let interface = setting.interface.into();
    let mut layout = read_layout(device, setting);
    let is_keyboard = setting.class == [CLASS_HID, SUBCLASS_BOOT, PROTOCOL_KEYBOARD];
    let mut reports = FULL_REPORTS;
    if is_keyboard
        && layout
            .as_ref()
            .is_none_or(|layout| layout.fields.is_empty())
    {
        layout = Layout::parse(BOOT_KEYBOARD);
        reports = BOOT_REPORTS;
    }
    let layout = layout.ok_or(Error::Nonsense)?;
    // Devices that refuse these usually behave like this anyway: they say something only when
    // it changes.
    if setting.class[1] == SUBCLASS_BOOT {
        let _ = device.set((SET_INTERFACE, SET_PROTOCOL, reports, interface), &[]);
    }
    let _ = device.set((SET_INTERFACE, SET_IDLE, 0, interface), &[]);

    let identity = &device.identity;
    let mut name = [identity.manufacturer.as_str(), identity.name.as_str()].join(" ");
    if name.trim().is_empty() {
        name = "USB input device".to_string();
    }
    let source = input::add(input::Identity {
        name: name.trim().to_string(),
        place: device.place(),
        serial: identity.serial.clone(),
        bus: input::BUS_USB,
        vendor: identity.vendor,
        product: identity.product,
        version: identity.revision,
        kinds: layout.kinds(),
        repeats_itself: false,
    });
    let receiver = Arc::new(Receiver {
        decoder: SpinLock::new(Decoder::new(layout)),
        source: source.clone(),
        is_stuck: AtomicBool::new(false),
        errors: AtomicU32::new(0),
    });
    let listener = {
        let receiver = receiver.clone();
        move |pipe: &Pipe| receiver.listen(pipe)
    };
    let result = device.open(endpoint, Some(Box::new(listener)));
    let started = result.and_then(|pipe| {
        let hid = Hid {
            device: device.clone(),
            pipe,
            receiver,
        };
        hid.queue()?;
        Ok(hid)
    });
    match started {
        Ok(hid) => Ok(Arc::new(hid)),
        Err(error) => {
            input::remove(&source);
            Err(error)
        }
    }
}

fn read_layout(device: &Device, setting: &Setting) -> Option<Layout> {
    // Its length, version, country, count, and then the kind and the length of the first.
    let hid = setting
        .others
        .iter()
        .find(|other| other[1] == DESCRIPTOR_HID && other.len() >= 9)?;
    let len = usize::from(u16::from_le_bytes([hid[7], hid[8]]));
    let mut bytes = alloc::vec![0; len.min(MOST_DESCRIPTOR)];
    let setup = (
        GET_INTERFACE,
        REQUEST_GET_DESCRIPTOR,
        DESCRIPTOR_REPORT,
        setting.interface.into(),
    );
    let len = device.get(setup, &mut bytes).ok()?;
    Layout::parse(&bytes[..len])
}

pub fn self_test() -> bool {
    let Some(layout) = Layout::parse(BOOT_KEYBOARD) else {
        return false;
    };
    let mut keyboard = Decoder::new(layout);
    use Change::{Absolute, Key, Relative};
    // Shift and A, then also Up, then too many, then nothing.
    let has_keys = keyboard.report(&[2, 0, 4, 0, 0, 0, 0, 0]) == [Key(42, true), Key(30, true)]
        && keyboard.report(&[2, 0, 4, 0x52, 0, 0, 0, 0]) == [Key(103, true)]
        && keyboard.report(&[2, 0, 1, 1, 1, 1, 1, 1]).is_empty()
        && keyboard.report(&[0; 8]) == [Key(42, false), Key(30, false), Key(103, false)];

    // Report 1: three buttons, five bits of nothing, X and Y with 12 bits, and a wheel with 8.
    // Report 2: one key for the volume out of a list. Report 3: a position.
    let mouse = [
        0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x85, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15,
        0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x05, 0x81, 0x03, 0x05, 0x01,
        0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0xf8, 0x26, 0xff, 0x07, 0x75, 0x0c, 0x95, 0x02, 0x81,
        0x06, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0x85,
        0x02, 0x05, 0x0c, 0x19, 0x00, 0x2a, 0xff, 0x03, 0x15, 0x00, 0x26, 0xff, 0x03, 0x75, 0x10,
        0x81, 0x00, 0x85, 0x03, 0x05, 0x01, 0x09, 0x30, 0x15, 0x00, 0x26, 0xff, 0x7f, 0x81, 0x02,
    ];
    let Some(layout) = Layout::parse(&mouse) else {
        return false;
    };
    let mut mouse = Decoder::new(layout);
    let has_mouse = mouse.report(&[1, 0b101, 0xfe, 0x3f, 0x00, 0xff])
        == [
            Relative(0, -2),
            Relative(1, 3),
            Relative(input::RELATIVE_WHEEL, -1),
            Key(input::BUTTON_LEFT, true),
            Key(input::BUTTON_LEFT + 2, true),
        ]
        && mouse.report(&[2, 0xe9, 0]) == [Key(115, true)]
        && mouse.report(&[2, 0, 0]) == [Key(115, false)]
        && mouse.report(&[3, 0x34, 0x12]) == [Absolute(0, 0x1234)]
        // What is missing counts as released.
        && mouse.report(&[1])
            == [
                Key(input::BUTTON_LEFT, false),
                Key(input::BUTTON_LEFT + 2, false),
            ];
    // Broken ones must only be refused.
    let is_careful = Layout::parse(&[0x27, 1]).is_none()
        && Layout::parse(&[0xb4]).is_none()
        && Layout::parse(&[
            0x09, 1, 0x77, 0xff, 0xff, 0xff, 0xff, 0x97, 9, 0, 0, 1, 0x81, 2,
        ])
        .is_none();
    has_keys && has_mouse && is_careful
}
