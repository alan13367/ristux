//! The variables of the shell.

use std::{
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

/// The elements of an array with text as keys, in the order in which they were added.
#[derive(Clone, Debug, Default)]
pub struct Map {
    entries: HashMap<Vec<u8>, (u64, Vec<u8>)>,
    next: u64,
}

impl Map {
    pub fn get(&self, key: &[u8]) -> Option<&Vec<u8>> {
        self.entries.get(key).map(|(_, value)| value)
    }

    pub fn set(&mut self, key: &[u8], value: Vec<u8>) {
        if let Some((_, old)) = self.entries.get_mut(key) {
            *old = value;
            return;
        }
        self.entries.insert(key.to_vec(), (self.next, value));
        self.next += 1;
    }

    pub fn remove(&mut self, key: &[u8]) {
        self.entries.remove(key);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn sorted(&self) -> Vec<(&Vec<u8>, &Vec<u8>)> {
        let mut entries: Vec<_> = self.entries.iter().collect();
        entries.sort_by_key(|(_, (number, _))| *number);
        entries
            .into_iter()
            .map(|(key, (_, value))| (key, value))
            .collect()
    }
}

#[derive(Clone, Debug, Default)]
pub enum Value {
    /// Declared, but without a value.
    #[default]
    Unset,
    Text(Vec<u8>),
    List(BTreeMap<i64, Vec<u8>>),
    Map(Map),
}

#[derive(Clone, Debug, Default)]
pub struct Variable {
    pub value: Value,
    pub is_exported: bool,
    pub is_readonly: bool,
    pub is_integer: bool,
    /// The value is the name of another variable.
    pub is_reference: bool,
    /// Whether all letters become small, or capitals.
    pub is_lower: bool,
    pub is_upper: bool,
    /// An array that was declared, but never got values.
    pub is_bare: bool,
}

impl Variable {
    /// The letters of `declare` for this one.
    pub fn letters(&self) -> String {
        let flags = [
            (matches!(self.value, Value::List(_)), 'a'),
            (matches!(self.value, Value::Map(_)), 'A'),
            (self.is_integer, 'i'),
            (self.is_reference, 'n'),
            (self.is_readonly, 'r'),
            (self.is_exported, 'x'),
            (self.is_lower, 'l'),
            (self.is_upper, 'u'),
        ];
        flags
            .into_iter()
            .filter(|(is_set, _)| *is_set)
            .map(|(_, letter)| letter)
            .collect()
    }

    /// The value where a single one is wanted, which is the first one of an array.
    pub fn text(&self) -> Option<&[u8]> {
        match &self.value {
            Value::Unset => None,
            Value::Text(text) => Some(text),
            Value::List(list) => list.get(&0).map(Vec::as_slice),
            Value::Map(map) => map.get(b"0").map(Vec::as_slice),
        }
    }
}

#[derive(Default)]
pub struct Variables {
    all: HashMap<Rc<str>, Variable>,
    /// For each function that runs, what its own variables hide.
    hidden: Vec<Vec<(Rc<str>, Option<Variable>)>>,
}

impl Variables {
    /// Follows variables that name others.
    pub fn resolve(&self, name: &str) -> Rc<str> {
        let mut name: Rc<str> = name.into();
        for _ in 0..16 {
            match self.all.get(&name) {
                Some(Variable {
                    value: Value::Text(target),
                    is_reference: true,
                    ..
                }) if !target.is_empty() => name = String::from_utf8_lossy(target).into(),
                _ => break,
            }
        }
        name
    }

    /// The variable with this name, without following it.
    pub fn exact(&self, name: &str) -> Option<&Variable> {
        self.all.get(name)
    }

    pub fn exact_mut(&mut self, name: &str) -> &mut Variable {
        if !self.all.contains_key(name) {
            self.all.insert(name.into(), Variable::default());
        }
        self.all.entry(name.into()).or_default()
    }

    pub fn get(&self, name: &str) -> Option<&Variable> {
        let variable = self.all.get(name)?;
        match variable.is_reference {
            true => self.all.get(&self.resolve(name)),
            false => Some(variable),
        }
    }

    pub fn text(&self, name: &str) -> Option<&[u8]> {
        self.get(name)?.text()
    }

    /// Sets `$_`.
    pub fn set_last(&mut self, word: Vec<u8>) {
        let variable = self.exact_mut("_");
        variable.value = Value::Text(word);
        variable.is_exported = false;
    }

    pub fn remove(&mut self, name: &str) {
        self.all.remove(name);
    }

    /// Whether the variable belongs to the current function.
    pub fn is_local(&self, name: &str) -> bool {
        self.hidden
            .last()
            .is_some_and(|hidden| hidden.iter().any(|(other, _)| **other == *name))
    }

    /// Removes a variable. One of a function keeps hiding the one outside.
    pub fn unset(&mut self, name: &str) {
        match self.is_local(name) {
            true => *self.exact_mut(name) = Variable::default(),
            false => self.remove(name),
        }
    }

    pub fn names(&self) -> Vec<Rc<str>> {
        let mut names: Vec<_> = self.all.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn enter_function(&mut self) {
        self.hidden.push(Vec::new());
    }

    pub fn is_in_function(&self) -> bool {
        !self.hidden.is_empty()
    }

    pub fn leave_function(&mut self) {
        for (name, old) in self.hidden.pop().unwrap_or_default().into_iter().rev() {
            match old {
                Some(old) => self.all.insert(name, old),
                None => self.all.remove(&name),
            };
        }
    }

    /// Makes a variable that belongs to the current function only.
    pub fn make_local(&mut self, name: &str) {
        let Some(hidden) = self.hidden.last_mut() else {
            return;
        };
        if hidden.iter().any(|(other, _)| **other == *name) {
            return;
        }
        let old = self.all.remove(name);
        let is_exported = old.as_ref().is_some_and(|old| old.is_exported);
        let name: Rc<str> = name.into();
        hidden.push((Rc::clone(&name), old));
        let new = Variable {
            is_exported,
            ..Variable::default()
        };
        self.all.insert(name, new);
    }

    /// What other programs get to see, as `name=value`.
    pub fn exported(&self) -> impl Iterator<Item = Vec<u8>> {
        self.all
            .iter()
            .filter(|(_, variable)| variable.is_exported)
            .filter_map(|(name, variable)| {
                let text = variable.text()?;
                Some([name.as_bytes(), b"=", text].concat())
            })
    }
}

/// Writes text so that the shell reads it as the same text again.
pub fn quote(text: &[u8]) -> Vec<u8> {
    if text.is_empty() {
        return b"''".to_vec();
    }
    let has_controls =
        text.iter().any(|byte| *byte < 32 || *byte == 127) || std::str::from_utf8(text).is_err();
    if has_controls {
        return quote_controls(text);
    }
    let mut quoted = Vec::new();
    for (index, byte) in text.iter().enumerate() {
        let is_plain = byte.is_ascii_alphanumeric() || b"%+-./:=@_".contains(byte) || *byte >= 128;
        let is_plain = is_plain || matches!(byte, b'~' | b'#') && index > 0;
        if !is_plain {
            quoted.push(b'\\');
        }
        quoted.push(*byte);
    }
    quoted
}

/// Writes text in the form `$'...'`.
fn quote_controls(text: &[u8]) -> Vec<u8> {
    let mut quoted = b"$'".to_vec();
    for part in text.utf8_chunks() {
        for char in part.valid().chars() {
            match char {
                '\x07' => quoted.extend(b"\\a"),
                '\x08' => quoted.extend(b"\\b"),
                '\x1b' => quoted.extend(b"\\E"),
                '\x0c' => quoted.extend(b"\\f"),
                '\n' => quoted.extend(b"\\n"),
                '\r' => quoted.extend(b"\\r"),
                '\t' => quoted.extend(b"\\t"),
                '\x0b' => quoted.extend(b"\\v"),
                '\\' => quoted.extend(b"\\\\"),
                '\'' => quoted.extend(b"\\'"),
                char if char.is_ascii_control() => {
                    quoted.extend(format!("\\{:03o}", char as u32).bytes())
                }
                char => quoted.extend(char.to_string().bytes()),
            }
        }
        for byte in part.invalid() {
            quoted.extend(format!("\\{byte:03o}").bytes());
        }
    }
    quoted.push(b'\'');
    quoted
}

/// Writes text in single quotes, as `set` and `alias` do.
pub fn single_quote(text: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for byte in text {
        match byte {
            b'\'' => quoted.extend(b"'\\''"),
            _ => quoted.push(*byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

/// Writes text in double quotes, as `declare -p` does.
pub fn double_quote(text: &[u8]) -> Vec<u8> {
    if text.iter().any(|byte| *byte < 32 || *byte == 127) {
        return quote_controls(text);
    }
    let mut quoted = vec![b'"'];
    for byte in text {
        if matches!(byte, b'"' | b'\\' | b'$' | b'`') {
            quoted.push(b'\\');
        }
        quoted.push(*byte);
    }
    quoted.push(b'"');
    quoted
}

/// Writes a variable as `declare -p` does.
pub fn declaration(name: &str, variable: &Variable) -> Vec<u8> {
    let letters = variable.letters();
    let letters = if letters.is_empty() { "-" } else { &letters };
    let mut line = format!("declare -{letters} {name}").into_bytes();
    if !matches!(variable.value, Value::Unset) && !variable.is_bare {
        line.push(b'=');
        line.extend(value_text(&variable.value));
    }
    line.push(b'\n');
    line
}

/// Writes a value as it could stand behind a `=`.
pub fn value_text(value: &Value) -> Vec<u8> {
    let mut text = vec![b'('];
    match value {
        Value::Unset => return Vec::new(),
        Value::Text(text) => return double_quote(text),
        Value::List(list) => {
            for (index, (key, value)) in list.iter().enumerate() {
                let space = if index > 0 { " " } else { "" };
                text.extend(format!("{space}[{key}]=").bytes());
                text.extend(double_quote(value));
            }
        }
        Value::Map(map) => {
            for (key, value) in map.sorted() {
                let is_plain = key
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(byte));
                text.push(b'[');
                text.extend(if is_plain {
                    key.clone()
                } else {
                    double_quote(key)
                });
                text.extend(b"]=");
                text.extend(double_quote(value));
                text.push(b' ');
            }
        }
    }
    text.push(b')');
    text
}
