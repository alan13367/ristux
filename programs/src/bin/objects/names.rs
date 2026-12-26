//! Turns names of functions back into what they are in the source.

/// The name in the source, or nothing if it is not one that a compiler has changed.
pub fn demangled(name: &str) -> Option<String> {
    // The end can be a version, or something that the compiler has added.
    let (base, version) = match name.find('@') {
        Some(at) => name.split_at(at),
        None => (name, ""),
    };
    if let Ok(name) = rustc_demangle::try_demangle(base) {
        return Some(format!("{name:#}{version}"));
    }
    if !base.starts_with("_Z") && !base.starts_with("___Z") {
        return None;
    }
    let symbol = cpp_demangle::Symbol::new(base).ok()?;
    let options = cpp_demangle::DemangleOptions::new();
    Some(format!(
        "{}{version}",
        symbol.demangle_with_options(&options).ok()?
    ))
}

pub fn shown(name: &str, is_demangled: bool) -> String {
    let changed = if is_demangled { demangled(name) } else { None };
    changed.unwrap_or_else(|| name.to_owned())
}

/// Changes all names in a text.
pub fn in_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let is_part = |it: char| it.is_alphanumeric() || "_$.".contains(it);
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(|it| !is_part(it)).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        result.push_str(&shown(word, true));
        let end = after.find(is_part).unwrap_or(after.len());
        let (between, after) = after.split_at(end);
        result.push_str(between);
        rest = after;
    }
    result
}
