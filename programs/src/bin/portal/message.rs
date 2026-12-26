//! The messages of D-Bus, as far as programs with windows use them.
//!
//! They come from programs that nobody has to trust, so everything has a limit: how long a message
//! is, how deep its values are, and how many there can be. What is wrong ends the connection.

/// The longest message. Those with files only have their names.
const LONGEST: usize = 1 << 20;
const DEEPEST: usize = 16;
/// Values of a message take more memory than its bytes.
const MOST_VALUES: usize = 1 << 16;
const LITTLE: u8 = b'l';

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Kind {
    #[default]
    Call = 1,
    Answer = 2,
    Failure = 3,
    Signal = 4,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Byte(u8),
    Bool(bool),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I64(i64),
    U64(u64),
    F64(f64),
    Text(String),
    Path(String),
    Signature(String),
    /// The type of the values, which also counts when there are none.
    Array(String, Vec<Value>),
    Struct(Vec<Value>),
    Entry(Box<(Value, Value)>),
    Variant(Box<Value>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Message {
    pub kind: Kind,
    /// Whether the sender waits for an answer.
    pub wants_answer: bool,
    pub serial: u32,
    pub answers: Option<u32>,
    pub path: String,
    pub interface: String,
    pub member: String,
    pub error: String,
    pub destination: String,
    pub sender: String,
    pub body: Vec<Value>,
}

/// Something in a message is not as it has to be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Broken;

type Result<T> = std::result::Result<T, Broken>;

impl Value {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn texts<T: Into<String>>(texts: impl IntoIterator<Item = T>) -> Self {
        let texts = texts.into_iter().map(Self::text);
        Self::Array("s".into(), texts.collect())
    }

    /// Named values of any type.
    pub fn table<'a>(entries: impl IntoIterator<Item = (&'a str, Value)>) -> Self {
        let entry = |(name, value): (&str, Value)| {
            Self::Entry(Box::new((Self::text(name), Self::Variant(Box::new(value)))))
        };
        Self::Array("{sv}".into(), entries.into_iter().map(entry).collect())
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) | Self::Path(text) => Some(text),
            Self::Variant(value) => value.as_text(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::Variant(value) => value.as_bool(),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Self::U32(value) => Some(*value),
            Self::Variant(value) => value.as_u32(),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Self::Array(_, values) | Self::Struct(values) => Some(values),
            Self::Variant(value) => value.as_list(),
            _ => None,
        }
    }

    /// Names of files are bytes with a zero at the end.
    pub fn as_bytes(&self) -> Option<Vec<u8>> {
        let byte = |value: &Value| match value {
            Self::Byte(byte) => Some(*byte),
            _ => None,
        };
        let mut bytes: Vec<u8> = self.as_list()?.iter().map(byte).collect::<Option<_>>()?;
        if bytes.last() == Some(&0) {
            bytes.pop();
        }
        Some(bytes)
    }

    /// What a table has under a name.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.as_list()?.iter().find_map(|entry| match entry {
            Self::Entry(entry) if entry.0.as_text() == Some(name) => Some(&entry.1),
            _ => None,
        })
    }

    fn signature(&self, out: &mut String) {
        match self {
            Self::Byte(_) => out.push('y'),
            Self::Bool(_) => out.push('b'),
            Self::I16(_) => out.push('n'),
            Self::U16(_) => out.push('q'),
            Self::I32(_) => out.push('i'),
            Self::U32(_) => out.push('u'),
            Self::I64(_) => out.push('x'),
            Self::U64(_) => out.push('t'),
            Self::F64(_) => out.push('d'),
            Self::Text(_) => out.push('s'),
            Self::Path(_) => out.push('o'),
            Self::Signature(_) => out.push('g'),
            Self::Array(kind, _) => {
                out.push('a');
                out.push_str(kind);
            }
            Self::Struct(values) => {
                out.push('(');
                values.iter().for_each(|value| value.signature(out));
                out.push(')');
            }
            Self::Entry(entry) => {
                out.push('{');
                entry.0.signature(out);
                entry.1.signature(out);
                out.push('}');
            }
            Self::Variant(_) => out.push('v'),
        }
    }
}

/// How the values of a type are aligned.
fn alignment(kind: u8) -> usize {
    match kind {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 4,
    }
}

/// The first complete type of a signature, and the rest.
fn split(signature: &str) -> Result<(&str, &str)> {
    fn end(bytes: &[u8], depth: usize) -> Result<usize> {
        if depth > DEEPEST {
            return Err(Broken);
        }
        match bytes.first().ok_or(Broken)? {
            b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b's' | b'o' | b'g'
            | b'v' | b'h' => Ok(1),
            b'a' => Ok(1 + end(&bytes[1..], depth + 1)?),
            open @ (b'(' | b'{') => {
                let close = if *open == b'(' { b')' } else { b'}' };
                let mut at = 1;
                let mut count = 0;
                while *bytes.get(at).ok_or(Broken)? != close {
                    at += end(&bytes[at..], depth + 1)?;
                    count += 1;
                }
                let is_right = if *open == b'(' { count > 0 } else { count == 2 };
                if is_right { Ok(at + 1) } else { Err(Broken) }
            }
            _ => Err(Broken),
        }
    }
    // All of these are ASCII.
    signature
        .split_at_checked(end(signature.as_bytes(), 0)?)
        .ok_or(Broken)
}

#[derive(Default)]
struct Writer {
    data: Vec<u8>,
}

impl Writer {
    fn align(&mut self, to: usize) {
        self.data.resize(self.data.len().next_multiple_of(to), 0);
    }

    fn number(&mut self, bytes: &[u8]) {
        self.align(bytes.len());
        self.data.extend_from_slice(bytes);
    }

    fn text(&mut self, text: &str) {
        self.number(&(text.len() as u32).to_le_bytes());
        self.data.extend_from_slice(text.as_bytes());
        self.data.push(0);
    }

    fn signature(&mut self, text: &str) {
        self.data.push(text.len() as u8);
        self.data.extend_from_slice(text.as_bytes());
        self.data.push(0);
    }

    fn value(&mut self, value: &Value) {
        match value {
            Value::Byte(value) => self.data.push(*value),
            Value::Bool(value) => self.number(&u32::from(*value).to_le_bytes()),
            Value::I16(value) => self.number(&value.to_le_bytes()),
            Value::U16(value) => self.number(&value.to_le_bytes()),
            Value::I32(value) => self.number(&value.to_le_bytes()),
            Value::U32(value) => self.number(&value.to_le_bytes()),
            Value::I64(value) => self.number(&value.to_le_bytes()),
            Value::U64(value) => self.number(&value.to_le_bytes()),
            Value::F64(value) => self.number(&value.to_le_bytes()),
            Value::Text(text) | Value::Path(text) => self.text(text),
            Value::Signature(text) => self.signature(text),
            Value::Array(kind, values) => {
                self.number(&[0; 4]);
                let length = self.data.len() - 4;
                // This gap is there without values, too, and does not count.
                self.align(alignment(kind.as_bytes()[0]));
                let start = self.data.len();
                values.iter().for_each(|value| self.value(value));
                let len = (self.data.len() - start) as u32;
                self.data[length..length + 4].copy_from_slice(&len.to_le_bytes());
            }
            Value::Struct(values) => {
                self.align(8);
                values.iter().for_each(|value| self.value(value));
            }
            Value::Entry(entry) => {
                self.align(8);
                self.value(&entry.0);
                self.value(&entry.1);
            }
            Value::Variant(value) => {
                let mut kind = String::new();
                value.signature(&mut kind);
                self.signature(&kind);
                self.value(value);
            }
        }
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    /// How many more values there may be.
    left: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], at: usize) -> Self {
        Self {
            data,
            at,
            left: MOST_VALUES,
        }
    }

    fn align(&mut self, to: usize) -> Result<()> {
        let end = self.at.next_multiple_of(to);
        let gap = self.data.get(self.at..end).ok_or(Broken)?;
        self.at = end;
        if gap.iter().all(|byte| *byte == 0) {
            Ok(())
        } else {
            Err(Broken)
        }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.at.checked_add(len).ok_or(Broken)?;
        let part = self.data.get(self.at..end).ok_or(Broken)?;
        self.at = end;
        Ok(part)
    }

    fn number<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.align(N)?;
        self.take(N)?.try_into().map_err(|_| Broken)
    }

    fn words(&mut self, len: usize) -> Result<String> {
        let text = std::str::from_utf8(self.take(len)?).map_err(|_| Broken)?;
        if self.take(1)? != [0] || text.contains('\0') {
            return Err(Broken);
        }
        Ok(text.to_string())
    }

    fn text(&mut self) -> Result<String> {
        let len = u32::from_le_bytes(self.number()?);
        self.words(len as usize)
    }

    fn signature(&mut self) -> Result<String> {
        let len = self.take(1)?[0];
        self.words(len.into())
    }

    fn value(&mut self, kind: &str, depth: usize) -> Result<Value> {
        self.left = self.left.checked_sub(1).ok_or(Broken)?;
        if depth > DEEPEST {
            return Err(Broken);
        }
        let inner = || kind.get(1..).ok_or(Broken);
        Ok(match kind.as_bytes().first().ok_or(Broken)? {
            b'y' => Value::Byte(self.take(1)?[0]),
            b'b' => match u32::from_le_bytes(self.number()?) {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                _ => return Err(Broken),
            },
            b'n' => Value::I16(i16::from_le_bytes(self.number()?)),
            b'q' => Value::U16(u16::from_le_bytes(self.number()?)),
            b'i' => Value::I32(i32::from_le_bytes(self.number()?)),
            // Files are not asked for, so their numbers mean nothing.
            b'u' | b'h' => Value::U32(u32::from_le_bytes(self.number()?)),
            b'x' => Value::I64(i64::from_le_bytes(self.number()?)),
            b't' => Value::U64(u64::from_le_bytes(self.number()?)),
            b'd' => Value::F64(f64::from_le_bytes(self.number()?)),
            b's' => Value::Text(self.text()?),
            b'o' => Value::Path(self.text()?),
            b'g' => Value::Signature(self.signature()?),
            b'a' => {
                let len = u32::from_le_bytes(self.number()?) as usize;
                let kind = inner()?;
                self.align(alignment(*kind.as_bytes().first().ok_or(Broken)?))?;
                let end = self.at.checked_add(len).ok_or(Broken)?;
                if end > self.data.len() {
                    return Err(Broken);
                }
                let mut values = Vec::new();
                while self.at < end {
                    values.push(self.value(kind, depth + 1)?);
                }
                if self.at != end {
                    return Err(Broken);
                }
                Value::Array(kind.to_string(), values)
            }
            b'(' => {
                self.align(8)?;
                let mut rest = kind.get(1..kind.len() - 1).ok_or(Broken)?;
                let mut values = Vec::new();
                while !rest.is_empty() {
                    let (first, others) = split(rest)?;
                    values.push(self.value(first, depth + 1)?);
                    rest = others;
                }
                Value::Struct(values)
            }
            b'{' => {
                self.align(8)?;
                let (name, rest) = split(inner()?)?;
                let name = self.value(name, depth + 1)?;
                let (value, _) = split(rest)?;
                Value::Entry(Box::new((name, self.value(value, depth + 1)?)))
            }
            b'v' => {
                let kind = self.signature()?;
                match split(&kind)? {
                    (_, "") => Value::Variant(Box::new(self.value(&kind, depth + 1)?)),
                    _ => return Err(Broken),
                }
            }
            _ => return Err(Broken),
        })
    }
}

impl Message {
    pub fn call(destination: &str, path: &str, interface: &str, member: &str) -> Self {
        Self {
            wants_answer: true,
            destination: destination.into(),
            path: path.into(),
            interface: interface.into(),
            member: member.into(),
            ..Self::default()
        }
    }

    pub fn signal(path: &str, interface: &str, member: &str, body: Vec<Value>) -> Self {
        Self {
            kind: Kind::Signal,
            path: path.into(),
            interface: interface.into(),
            member: member.into(),
            body,
            ..Self::default()
        }
    }

    pub fn answer(&self, body: Vec<Value>) -> Self {
        Self {
            kind: Kind::Answer,
            answers: Some(self.serial),
            destination: self.sender.clone(),
            body,
            ..Self::default()
        }
    }

    pub fn failure(&self, name: &str, text: &str) -> Self {
        Self {
            kind: Kind::Failure,
            error: name.into(),
            ..self.answer(vec![Value::text(text)])
        }
    }

    /// The bytes of the message, with this number.
    pub fn to_bytes(&self, serial: u32) -> Vec<u8> {
        let mut signature = String::new();
        let mut body = Writer::default();
        for value in &self.body {
            value.signature(&mut signature);
            body.value(value);
        }
        let mut fields = Vec::new();
        let mut add = |number: u8, value: Value| {
            fields.push(Value::Struct(vec![
                Value::Byte(number),
                Value::Variant(Box::new(value)),
            ]));
        };
        if !self.path.is_empty() {
            add(1, Value::Path(self.path.clone()));
        }
        for (number, text) in [
            (2, &self.interface),
            (3, &self.member),
            (4, &self.error),
            (6, &self.destination),
        ] {
            if !text.is_empty() {
                add(number, Value::text(text));
            }
        }
        if let Some(answers) = self.answers {
            add(5, Value::U32(answers));
        }
        if !signature.is_empty() {
            add(8, Value::Signature(signature));
        }
        let mut out = Writer::default();
        // Only those who want an answer get one.
        let flags = u8::from(!self.wants_answer);
        out.data
            .extend_from_slice(&[LITTLE, self.kind as u8, flags, 1]);
        out.number(&(body.data.len() as u32).to_le_bytes());
        out.number(&serial.to_le_bytes());
        out.value(&Value::Array("(yv)".into(), fields));
        out.align(8);
        out.data.extend_from_slice(&body.data);
        out.data
    }

    /// How many bytes the message at the start of these has, if that can be seen already.
    pub fn length(data: &[u8]) -> Result<Option<usize>> {
        let Some(start) = data.get(..16) else {
            return Ok(None);
        };
        if start[0] != LITTLE || start[3] != 1 {
            return Err(Broken);
        }
        let number = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|it| start[at + it])) as usize;
        let (body, fields) = (number(4), number(12));
        if body > LONGEST || fields > LONGEST {
            return Err(Broken);
        }
        Ok(Some((16 + fields).next_multiple_of(8) + body))
    }

    /// Reads a whole message.
    pub fn read(data: &[u8]) -> Result<Self> {
        let mut message = Self {
            kind: match data.get(1).ok_or(Broken)? {
                1 => Kind::Call,
                2 => Kind::Answer,
                3 => Kind::Failure,
                4 => Kind::Signal,
                _ => return Err(Broken),
            },
            wants_answer: data.get(2).ok_or(Broken)? & 1 == 0,
            ..Self::default()
        };
        let mut reader = Reader::new(data, 8);
        message.serial = u32::from_le_bytes(reader.number()?);
        let fields = reader.value("a(yv)", 0)?;
        let mut signature = String::new();
        for field in fields.as_list().into_iter().flatten() {
            let Some([Value::Byte(number), Value::Variant(value)]) = field.as_list() else {
                return Err(Broken);
            };
            let place = match (number, &**value) {
                (1, Value::Path(_)) => &mut message.path,
                (2, Value::Text(_)) => &mut message.interface,
                (3, Value::Text(_)) => &mut message.member,
                (4, Value::Text(_)) => &mut message.error,
                (6, Value::Text(_)) => &mut message.destination,
                (7, Value::Text(_)) => &mut message.sender,
                (5, Value::U32(serial)) => {
                    message.answers = Some(*serial);
                    continue;
                }
                (8, Value::Signature(text)) => {
                    signature.clone_from(text);
                    continue;
                }
                (0..=8, _) => return Err(Broken),
                _ => continue,
            };
            *place = value.as_text().unwrap_or_default().to_string();
        }
        reader.align(8)?;
        let mut rest = &*signature;
        while !rest.is_empty() {
            let (first, others) = split(rest)?;
            message.body.push(reader.value(first, 0)?);
            rest = others;
        }
        if reader.at == data.len() {
            Ok(message)
        } else {
            Err(Broken)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Message {
        let options = Value::table([
            ("handle_token", Value::text("t1")),
            ("multiple", Value::Bool(true)),
            (
                "current_folder",
                Value::Array(
                    "y".into(),
                    b"/home/a\0".iter().copied().map(Value::Byte).collect(),
                ),
            ),
            (
                "filters",
                Value::Array(
                    "(sa(us))".into(),
                    vec![Value::Struct(vec![
                        Value::text("Pictures"),
                        Value::Array(
                            "(us)".into(),
                            vec![Value::Struct(vec![Value::U32(0), Value::text("*.png")])],
                        ),
                    ])],
                ),
            ),
        ]);
        Message {
            body: vec![Value::text(""), Value::text("Öffnen"), options],
            ..Message::call("org.a", "/org/a", "org.a.B", "OpenFile")
        }
    }

    #[test]
    fn messages_stay_the_same() {
        let message = example();
        let data = message.to_bytes(7);
        assert_eq!(Message::length(&data), Ok(Some(data.len())));
        assert_eq!(Message::length(&data[..15]), Ok(None));
        let read = Message::read(&data).unwrap();
        assert_eq!(
            read,
            Message {
                serial: 7,
                ..message
            }
        );
        let options = &read.body[2];
        assert_eq!(options.get("multiple").and_then(Value::as_bool), Some(true));
        assert_eq!(
            options.get("current_folder").and_then(Value::as_bytes),
            Some(b"/home/a".to_vec())
        );
        let answer = read.answer(vec![Value::Array("s".into(), Vec::new()), Value::F64(0.5)]);
        let answer = Message::read(&answer.to_bytes(1)).unwrap();
        assert_eq!(answer.answers, Some(7));
        assert_eq!(answer.body[1], Value::F64(0.5));
    }

    /// The first message of `dbus-send` in the description of the protocol.
    #[test]
    fn bytes_are_those_of_others() {
        let hello = Message::call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
        );
        let data = hello.to_bytes(1);
        assert_eq!(data[..16], *b"l\x01\0\x01\0\0\0\0\x01\0\0\0\x6d\0\0\0");
        assert_eq!(data[16..24], *b"\x01\x01o\0\x15\0\0\0");
        assert_eq!(data.len(), 128);
    }

    #[test]
    fn broken_messages_are_refused() {
        let data = example().to_bytes(1);
        for len in 16..data.len() {
            assert_eq!(Message::read(&data[..len]), Err(Broken), "{len}");
        }
        // Whatever a byte is, nothing breaks.
        for at in 0..data.len() {
            for value in [0, 1, 4, 0x28, 0x61, 0x7f, 0xff] {
                let mut data = data.clone();
                data[at] = value;
                let _ = Message::length(&data);
                let _ = Message::read(&data);
            }
        }
        let mut deep = Value::Byte(1);
        for _ in 0..40 {
            deep = Value::Variant(Box::new(deep));
        }
        let message = Message {
            body: vec![deep],
            ..example()
        };
        assert_eq!(Message::read(&message.to_bytes(1)), Err(Broken));
        assert!(split("a").is_err() && split("(").is_err() && split("()").is_err());
        assert!(split("a{s}").is_err() && split("a{sv}s") == Ok(("a{sv}", "s")));
        assert!(split(&"a".repeat(100)).is_err());
    }
}
