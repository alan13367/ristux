//! What variables hold.

use std::{
    borrow::Cow,
    cell::RefCell,
    cmp::Ordering,
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
    rc::Rc,
};

use ristux_programs::format::Spec;

use crate::lex;

#[derive(Clone, Debug, Default)]
pub enum Value {
    /// Of a variable that was never set: both 0 and an empty text.
    #[default]
    Empty,
    Number(f64),
    Text(Rc<[u8]>),
    /// A text that something was added to, and maybe will be again.
    Grown(Rc<Vec<u8>>),
    /// From outside. It counts as a number if it looks like one.
    Input(Rc<[u8]>),
    /// Only as an element of another array.
    Array(Rc<RefCell<Array>>),
}

/// The number at the start of a text.
pub fn number_in(text: &[u8]) -> f64 {
    let start = text.iter().position(|byte| !byte.is_ascii_whitespace());
    match &text[start.unwrap_or(text.len())..] {
        b"+inf" => return f64::INFINITY,
        b"-inf" => return f64::NEG_INFINITY,
        b"+nan" | b"-nan" => return f64::NAN,
        _ => {}
    }
    lex::number(&text[start.unwrap_or(text.len())..], false).0
}

/// The number that a text from outside stands for, if it is nothing else.
fn whole_number(text: &[u8]) -> Option<f64> {
    let text = text.trim_ascii();
    // Most texts end the search here.
    if !matches!(text.first()?, b'0'..=b'9' | b'.' | b'+' | b'-') {
        return None;
    }
    let (value, len) = lex::number(text, false);
    if len == text.len() {
        return Some(value);
    }
    match text {
        b"+inf" => Some(f64::INFINITY),
        b"-inf" => Some(f64::NEG_INFINITY),
        b"+nan" | b"-nan" => Some(f64::NAN),
        _ => None,
    }
}

/// Writes a number with a format such as `%.6g`, but whole ones as they are.
pub fn number_text(value: f64, format: &[u8]) -> Vec<u8> {
    if value.is_nan() {
        return if value.is_sign_negative() {
            b"-nan".to_vec()
        } else {
            b"+nan".to_vec()
        };
    }
    if value.is_infinite() {
        return if value < 0.0 {
            b"-inf".to_vec()
        } else {
            b"+inf".to_vec()
        };
    }
    if value == value.trunc() {
        if value.abs() < 1e18 {
            return (value as i64).to_string().into_bytes();
        }
        return format!("{value:.0}").into_bytes();
    }
    if format == b"%.6g" {
        return Spec::default().float(b'g', value);
    }
    printf(format, &mut |_| Some(Value::Number(value)), b"%.6g").unwrap_or_default()
}

impl Value {
    pub fn text_of(text: &[u8]) -> Self {
        Self::Text(text.into())
    }

    pub fn of(condition: bool) -> Self {
        Self::Number(f64::from(u8::from(condition)))
    }

    pub fn number(&self) -> f64 {
        match self {
            Self::Empty => 0.0,
            Self::Number(value) => *value,
            Self::Text(text) | Self::Input(text) => number_in(text),
            Self::Grown(text) => number_in(text),
            Self::Array(_) => 0.0,
        }
    }

    /// The text, where numbers that are not whole need a format.
    pub fn text(&self, format: &[u8]) -> Rc<[u8]> {
        match self {
            Self::Empty => Rc::from([]),
            Self::Number(value) => number_text(*value, format).into(),
            Self::Text(text) | Self::Input(text) => Rc::clone(text),
            Self::Grown(text) => text.as_slice().into(),
            Self::Array(_) => Rc::from([]),
        }
    }

    pub fn bytes(&self, format: &[u8]) -> Cow<'_, [u8]> {
        match self {
            Self::Empty => Cow::Borrowed(&[]),
            Self::Number(value) => Cow::Owned(number_text(*value, format)),
            Self::Text(text) | Self::Input(text) => Cow::Borrowed(text),
            Self::Grown(text) => Cow::Borrowed(text),
            Self::Array(_) => Cow::Borrowed(&[]),
        }
    }

    pub fn is_true(&self) -> bool {
        match self {
            Self::Empty => false,
            Self::Number(value) => *value != 0.0,
            Self::Text(text) => !text.is_empty(),
            Self::Grown(text) => !text.is_empty(),
            Self::Array(_) => true,
            Self::Input(text) => whole_number(text).map_or(!text.is_empty(), |value| value != 0.0),
        }
    }

    /// The number, unless this is a text.
    fn as_number(&self) -> Option<f64> {
        match self {
            Self::Empty => Some(0.0),
            Self::Number(value) => Some(*value),
            Self::Text(_) | Self::Grown(_) | Self::Array(_) => None,
            Self::Input(text) => whole_number(text),
        }
    }

    pub fn is_number(&self) -> bool {
        self.as_number().is_some()
    }

    /// Compares as numbers if both are some, and otherwise as texts.
    pub fn compare(&self, other: &Self, format: &[u8]) -> Option<Ordering> {
        match (self.as_number(), other.as_number()) {
            (Some(a), Some(b)) => a.partial_cmp(&b),
            _ => Some(self.bytes(format).cmp(&other.bytes(format))),
        }
    }
}

/// A fast hash for short keys that nobody chooses to do harm.
#[derive(Default)]
pub struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    fn write(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(8) {
            let mut word = [0; 8];
            word[..part.len()].copy_from_slice(part);
            let mixed = self.0.rotate_left(5) ^ u64::from_le_bytes(word) ^ part.len() as u64;
            self.0 = mixed.wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
}

/// An array, which keeps the order in which its elements were added.
#[derive(Debug, Default)]
pub struct Array {
    places: HashMap<Rc<[u8]>, usize, BuildHasherDefault<KeyHasher>>,
    entries: Vec<Option<(Rc<[u8]>, Value)>>,
}

impl Array {
    pub fn len(&self) -> usize {
        self.places.len()
    }

    pub fn contains(&self, key: &[u8]) -> bool {
        self.places.contains_key(key)
    }

    pub fn get(&self, key: &[u8]) -> Option<&Value> {
        let entry = self.entries.get(*self.places.get(key)?)?;
        entry.as_ref().map(|(_, value)| value)
    }

    /// The element, which is added if there is none.
    pub fn element(&mut self, key: &[u8]) -> &mut Value {
        let place = match self.places.get(key) {
            Some(place) => *place,
            None => {
                let key: Rc<[u8]> = key.into();
                self.places.insert(Rc::clone(&key), self.entries.len());
                self.entries.push(Some((key, Value::Empty)));
                self.entries.len() - 1
            }
        };
        // The places only lead to entries that are there.
        &mut self.entries[place]
            .get_or_insert_with(|| (key.into(), Value::Empty))
            .1
    }

    pub fn set(&mut self, key: &[u8], value: Value) {
        *self.element(key) = value;
    }

    pub fn remove(&mut self, key: &[u8]) {
        let Some(place) = self.places.remove(key) else {
            return;
        };
        self.entries[place] = None;
        if self.entries.len() > 32 && self.places.len() * 2 < self.entries.len() {
            self.entries.retain(Option::is_some);
            for (place, entry) in self.entries.iter().enumerate() {
                if let Some(old) = entry.as_ref().and_then(|(key, _)| self.places.get_mut(key)) {
                    *old = place;
                }
            }
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn iter(&self) -> impl Iterator<Item = &(Rc<[u8]>, Value)> {
        self.entries.iter().flatten()
    }
}

/// What a variable is, which shows only when it is used.
#[derive(Clone, Debug)]
pub enum Cell {
    Value(Value),
    Array(Rc<RefCell<Array>>),
}

impl Default for Cell {
    fn default() -> Self {
        Self::Value(Value::Empty)
    }
}

/// Writes values as `printf` does. The function gives one value after the other.
pub fn printf(
    format: &[u8],
    next: &mut dyn FnMut(Option<usize>) -> Option<Value>,
    convert: &[u8],
) -> Result<Vec<u8>, String> {
    let missing = || {
        let shown = String::from_utf8_lossy(format);
        format!("not enough arguments to satisfy format string `{shown}'")
    };
    let mut text = Vec::new();
    let mut at = 0;
    while let Some(byte) = format.get(at) {
        at += 1;
        if *byte != b'%' {
            text.push(*byte);
            continue;
        }
        let start = at - 1;
        let mut spec = Spec::default();
        // `%2$s` names the argument.
        let digits = format[at..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        let mut position = None;
        if digits > 0 && format.get(at + digits) == Some(&b'$') {
            position = Some(number_in(&format[at..at + digits]) as usize);
            at += digits + 1;
        }
        // Digits have no groups in the usual locale.
        while format
            .get(at)
            .is_some_and(|flag| *flag == b'\'' || spec.set_flag(*flag))
        {
            at += 1;
        }
        let mut size = |at: &mut usize| -> Result<Option<i64>, String> {
            if format.get(*at) == Some(&b'*') {
                *at += 1;
                return Ok(Some(next(None).ok_or_else(missing)?.number() as i64));
            }
            let digits = format[*at..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            let number = number_in(&format[*at..*at + digits]) as i64;
            *at += digits;
            Ok((digits > 0).then_some(number))
        };
        const LIMIT: u64 = 1 << 28;
        if let Some(width) = size(&mut at)? {
            spec.left |= width < 0;
            spec.width = width.unsigned_abs().min(LIMIT) as usize;
        }
        if format.get(at) == Some(&b'.') {
            at += 1;
            let precision = size(&mut at)?.unwrap_or(0);
            spec.precision = usize::try_from(precision).ok();
        }
        while matches!(format.get(at), Some(b'l' | b'h' | b'L' | b'q')) {
            at += 1;
        }
        let Some(letter) = format.get(at) else {
            text.extend(&format[start..]);
            break;
        };
        at += 1;
        if *letter == b'%' {
            text.push(b'%');
            continue;
        }
        if !b"cdiouxXeEfFgGaAs".contains(letter) {
            text.extend(&format[start..at]);
            continue;
        }
        let value = next(position).ok_or_else(missing)?;
        text.extend(match letter {
            b's' => spec.text(&value.bytes(convert)),
            b'c' => {
                spec.precision = Some(1);
                match value.is_number() && !matches!(value, Value::Empty) {
                    true => {
                        let code = value.number() as u32;
                        let char = char::from_u32(code).unwrap_or('\u{fffd}');
                        spec.text(char.to_string().as_bytes())
                    }
                    false => spec.text(&value.bytes(convert)),
                }
            }
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => {
                let number = value.number();
                if number.is_finite() {
                    let whole = number.trunc() as i128;
                    match letter {
                        b'd' | b'i' => spec.integer(b'd', whole),
                        _ if whole < 0 && whole >= i64::MIN.into() => {
                            spec.integer(*letter, i128::from(whole as i64 as u64))
                        }
                        _ if whole < 0 => spec.integer(b'd', whole),
                        _ => spec.integer(*letter, whole),
                    }
                } else {
                    spec.text(&number_text(number, convert))
                }
            }
            _ => {
                let number = value.number();
                match number.is_finite() {
                    true => spec.float(*letter, number),
                    false => {
                        spec.precision = None;
                        spec.text(&number_text(number, convert))
                    }
                }
            }
        });
    }
    Ok(text)
}
