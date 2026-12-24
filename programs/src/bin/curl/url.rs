//! The parts of an address.

use std::fmt;

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Url {
    pub scheme: String,
    pub user: Option<(String, String)>,
    /// Without the brackets of an IPv6 address.
    pub host: String,
    pub port: Option<u16>,
    /// The path and the question, ready to be sent.
    pub path: String,
    pub fragment: Option<String>,
}

pub fn unescape(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let digits = text.get(at + 1..at + 3).filter(|_| bytes[at] == b'%');
        match digits.and_then(|digits| u8::from_str_radix(digits, 16).ok()) {
            Some(byte) => {
                result.push(byte);
                at += 3;
            }
            None => {
                result.push(bytes[at]);
                at += 1;
            }
        }
    }
    result
}

pub fn escape(bytes: &[u8]) -> String {
    let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte);
    let escape = |byte: &u8| match is_plain(*byte) {
        true => char::from(*byte).to_string(),
        false => format!("%{byte:02X}"),
    };
    bytes.iter().map(escape).collect()
}

/// Escapes only what cannot be sent at all.
fn clean(path: &str) -> String {
    path.bytes()
        .map(|byte| match byte {
            0x21..=0x7e => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Takes `.` and `..` out of a path.
fn shorten(path: &str) -> String {
    let (path, question) = match path.find('?') {
        Some(at) => path.split_at(at),
        None => (path, ""),
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut names = path.split('/').skip(1).peekable();
    while let Some(name) = names.next() {
        let is_last = names.peek().is_none();
        match name {
            "." | ".." => {
                if name == ".." {
                    parts.pop();
                }
                if is_last {
                    parts.push("");
                }
            }
            _ => parts.push(name),
        }
    }
    format!("/{}{question}", parts.join("/"))
}

impl Url {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.contains(|char: char| char == ' ' || char.is_ascii_control()) {
            return Err("URL rejected: Malformed input to a URL function".into());
        }
        let (text, fragment) = match text.split_once('#') {
            Some((text, fragment)) => (text, Some(fragment.to_owned())),
            None => (text, None),
        };
        let is_scheme = |scheme: &str| {
            scheme.starts_with(|char: char| char.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|char| char.is_ascii_alphanumeric() || "+-.".contains(char))
        };
        let (scheme, rest) = match text
            .split_once("://")
            .filter(|(scheme, _)| is_scheme(scheme))
        {
            Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
            None => (String::from("http"), text),
        };
        if scheme == "file" {
            let path = rest.strip_prefix("localhost").unwrap_or(rest);
            return Ok(Self {
                scheme,
                path: path.to_owned(),
                ..Self::default()
            });
        }
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (place, path) = rest.split_at(end);
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        let (user, place) = match place.rsplit_once('@') {
            Some((user, place)) => (Some(user), place),
            None => (None, place),
        };
        let user = user.map(|user| {
            let (name, password) = user.split_once(':').unwrap_or((user, ""));
            let text = |part: &str| String::from_utf8_lossy(&unescape(part)).into_owned();
            (text(name), text(password))
        });
        let bad_port = "URL rejected: Port number was not a decimal number between 0 and 65535";
        let (host, port) = match place.strip_prefix('[') {
            Some(rest) => {
                let (host, rest) = rest
                    .split_once(']')
                    .ok_or("URL rejected: Bad IPv6 address")?;
                (host, rest.strip_prefix(':').unwrap_or(rest))
            }
            None => place.split_once(':').unwrap_or((place, "")),
        };
        let port = match port {
            "" => None,
            port => Some(port.parse().map_err(|_| bad_port)?),
        };
        if host.is_empty() {
            return Err("URL rejected: No host part in the URL".into());
        }
        Ok(Self {
            scheme,
            user,
            host: host.to_owned(),
            port,
            path: clean(&path),
            fragment,
        })
    }

    /// The address that a text on the page of this address leads to.
    pub fn join(&self, text: &str) -> Result<Self, String> {
        let text = text.trim();
        let colon = text
            .find(':')
            .filter(|at| text[..*at].bytes().all(|byte| byte.is_ascii_alphanumeric()));
        if colon.is_some() && text.contains("://") {
            return Self::parse(&clean(text));
        }
        if let Some(rest) = text.strip_prefix("//") {
            return Self::parse(&format!("{}://{rest}", self.scheme));
        }
        let (text, fragment) = match text.split_once('#') {
            Some((text, fragment)) => (text, Some(fragment.to_owned())),
            None => (text, None),
        };
        let own = self.path.split('?').next().unwrap_or("/");
        let path = match text.chars().next() {
            None => self.path.clone(),
            Some('/') => shorten(&clean(text)),
            Some('?') => format!("{own}{}", clean(text)),
            Some(_) => {
                let directory = &own[..own.rfind('/').map_or(0, |at| at + 1)];
                shorten(&format!("{directory}{}", clean(text)))
            }
        };
        Ok(Self {
            path,
            fragment,
            ..self.clone()
        })
    }

    pub fn shorten(&mut self) {
        self.path = shorten(&self.path);
    }

    pub fn port(&self) -> u16 {
        self.port
            .unwrap_or(if self.scheme == "https" { 443 } else { 80 })
    }

    /// The host as it is written in addresses.
    pub fn shown_host(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// The host for a request, with the port only if it is an unusual one.
    pub fn place(&self) -> String {
        let usual = Self {
            port: None,
            ..self.clone()
        }
        .port();
        match self.port() {
            port if port == usual => self.shown_host(),
            port => format!("{}:{port}", self.shown_host()),
        }
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.scheme == "file" {
            return write!(f, "file://{}", self.path);
        }
        write!(f, "{}://", self.scheme)?;
        if let Some((name, password)) = &self.user {
            write!(f, "{}", escape(name.as_bytes()))?;
            if !password.is_empty() {
                write!(f, ":{}", escape(password.as_bytes()))?;
            }
            write!(f, "@")?;
        }
        write!(f, "{}", self.shown_host())?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        write!(f, "{}", self.path)?;
        match &self.fragment {
            Some(fragment) => write!(f, "#{fragment}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts() {
        let url = Url::parse("https://me:p%40ss@Example.org:8443/a%20b/../c?x=ñ#top").unwrap();
        assert_eq!(url.host, "Example.org");
        assert_eq!(url.user, Some(("me".into(), "p@ss".into())));
        assert_eq!((url.port(), url.place()), (8443, "Example.org:8443".into()));
        assert_eq!(url.path, "/a%20b/../c?x=%C3%B1");
        assert_eq!(url.fragment.as_deref(), Some("top"));
        assert_eq!(
            Url::parse("localhost").unwrap().to_string(),
            "http://localhost/"
        );
        assert_eq!(
            Url::parse("[::1]:80/x").unwrap().to_string(),
            "http://[::1]:80/x"
        );
        assert_eq!(Url::parse("a.org?q").unwrap().path, "/?q");
        assert!(Url::parse("http://").is_err());
        assert!(Url::parse("http://a:99999/").is_err());
    }

    #[test]
    fn links() {
        let url = Url::parse("http://a.org/b/c?d").unwrap();
        let to = |text: &str| url.join(text).unwrap().to_string();
        assert_eq!(to("x"), "http://a.org/b/x");
        assert_eq!(to("../x/./y/.."), "http://a.org/x/");
        assert_eq!(to("/x?u=http://b"), "http://a.org/x?u=http://b");
        assert_eq!(to("?e"), "http://a.org/b/c?e");
        assert_eq!(to("//b.org/z"), "http://b.org/z");
        assert_eq!(to("https://b.org"), "https://b.org/");
    }
}
